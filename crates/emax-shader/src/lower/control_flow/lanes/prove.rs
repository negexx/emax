//! The C4 stage two proof: rules Q1–Q13 before anything is emitted.
//!
//! Stage two lowers acyclic per-lane control flow. A DXIL invocation is one RDNA lane, so it
//! only needs its own bit of every mask; [`super::mask`] evaluates those bits symbolically.
//! This pass checks the rules the design fixes, in order, and refuses anything outside them
//! with a typed [`ShaderError`] at the instruction that breaks the rule. The rule table is
//! `docs/superpowers/specs/2026-12-02-phase1-c4-stage-two-design.md`.
//!
//! The proof produces the mask map, each block's path condition, each instruction's guard and
//! the execz branch bits for the emitter. The divergent blocks and each block's immediate
//! post-dominator are computed here for Q8 and Q13; they are not proof outputs.

use std::collections::{HashMap, HashSet};

use crate::error::ShaderError;
use crate::generated::Encoding;
use crate::ir::{self, Exit, Reg, Value};
use crate::isa::Operand;
use crate::lower::{ComputeInterface, unsupported};

use super::super::uniform;
use super::super::{plain_compare, unsupported_at};
use super::common::{
    constant_bits, is_bitwise, is_compare, is_mask_register, is_saveexec, operand_register,
    source_operands,
};
use super::mask::{MASK_NODE_CAP, MaskExpr, MaskMap, Masks, bit, evaluate, first_invalid_read};

/// What a proved stage two program hands its later stages: the mask map, the path conditions,
/// the instruction guards and the execz branch bits.
pub(super) struct Proof {
    pub(super) masks: Masks,
    pub(super) mask_map: MaskMap,
    pub(super) conditions: Vec<MaskExpr>,
    pub(super) guards: Vec<Vec<MaskExpr>>,
    pub(super) execz: HashMap<usize, MaskExpr>,
}

/// Proves Q1–Q13 of the design, in order, before anything is emitted.
pub(super) fn prove(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Proof, ShaderError> {
    // Q1: P1–P7, shared with stage one.
    uniform::prove_structure(function)?;
    // Q2: registers.
    registers(function)?;
    // Q3: conditional exits and EXEC-writing forms.
    exits(function)?;
    // Q4: the mask domain.
    let mut masks = Masks::new(MASK_NODE_CAP);
    let mask_map = mask_domain(function, &mut masks)?;
    // Q5: no whole-wave observation.
    whole_wave_readers(function, &mask_map)?;
    // Q6: compares.
    compares(function)?;
    // Q7: acyclic divergence.
    acyclic(function, &mask_map)?;
    // Q8: scalars in divergent blocks.
    let post_dominators = post_dominators(function);
    let divergent = divergent_blocks(function, &post_dominators);
    divergent_scalars(function, &divergent, &mask_map)?;
    // Q9: mask joins.
    mask_joins(function, &mask_map)?;

    let execz = execz_bits(function, &mask_map)?;
    let conditions = path_conditions(function, &mut masks, &execz)?;
    let guards = guards(function, &mask_map, &masks)?;

    // Q10: memory under a guard.
    guarded_memory(
        function,
        iface,
        mask_map.entry_exec(),
        &mut masks,
        &conditions,
        &guards,
        &divergent,
    )?;
    // Q11: P11 with more than one invocation.
    memory_in_cycles(function, iface)?;
    // Q12: P12, shared with stage one.
    uniform::prove_ends(function)?;
    // Q13: execz skips.
    execz_skips(
        function,
        &mask_map,
        &masks,
        &guards,
        &execz,
        &post_dominators,
    )?;

    Ok(Proof {
        masks,
        mask_map,
        conditions,
        guards,
        execz,
    })
}

const EXEC_DWORDS: [u8; 2] = [126, 127];

fn is_exec_dword(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if EXEC_DWORDS.contains(&code))
}

/// A register outside the user SGPRs and the two mask pairs: M0, a trap temporary, or a code
/// past the register file.
fn is_system_register(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if code >= 106 && !matches!(code, 106 | 107 | 126 | 127))
}

fn is_wrexec(inst: &ir::Inst) -> bool {
    inst.name().contains("wrexec")
}

/// Whether the instruction is a mask producer by name: a compare, a saveexec or wrexec, or a
/// plain bitwise operation (which writes a mask only when its operands make it one).
fn mask_producer(inst: &ir::Inst) -> bool {
    is_compare(inst) || is_saveexec(inst) || is_wrexec(inst) || is_bitwise(inst.name())
}

/// Whether the instruction takes a VCC/EXEC operand as a mask: a saveexec, a wrexec, a VCC or
/// EXEC branch, or a plain bitwise operation of the mask algebra. A compare reading VCC or EXEC
/// as an operand reads it as data; its own mask read is the implicit `exec_mask`.
fn consumes_mask(inst: &ir::Inst) -> bool {
    is_saveexec(inst)
        || is_wrexec(inst)
        || matches!(
            inst.name(),
            "s_cbranch_execz" | "s_cbranch_execnz" | "s_cbranch_vccz" | "s_cbranch_vccnz"
        )
        || is_bitwise(inst.name())
}

/// Q2: no read or write of a system register. VCC and EXEC are mask registers: a write to one
/// is a mask use only for a mask producer, and a read of one only for an instruction that takes
/// it as a mask. A compare's operand is data; its own mask read is the implicit `exec_mask`.
fn registers(function: &ir::Function) -> Result<(), ShaderError> {
    for block in &function.blocks {
        for inst in &block.insts {
            let producer = mask_producer(inst);
            let operand_mask = consumes_mask(inst);
            for &(reg, _) in &inst.reads {
                if is_system_register(reg) || (is_mask_register(reg) && !operand_mask) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in &inst.exec_mask {
                if !is_exec_dword(reg) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in &inst.preserved {
                if is_mask_register(reg) || is_system_register(reg) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in &inst.writes {
                if is_system_register(reg) || (is_mask_register(reg) && !producer) {
                    return Err(unsupported(inst));
                }
            }
        }
    }
    Ok(())
}

/// Q3: every conditional exit is `s_cbranch_scc0/1` on an `s_cmp_eq_u32` in the same block, per
/// P10, or `s_cbranch_execz`. `s_cbranch_execnz`, VCC branches, `s_*_wrexec` and anything else
/// are refused.
fn exits(function: &ir::Function) -> Result<(), ShaderError> {
    for block in &function.blocks {
        let Exit::Branch { .. } = block.exit else {
            if matches!(block.exit, Exit::Indirect) {
                return Err(unsupported_at(block));
            }
            continue;
        };
        let Some(branch) = block.insts.last() else {
            return Err(ShaderError::Malformed {
                pc: block.pc,
                what: "a conditional branch without an instruction",
            });
        };
        match branch.name() {
            "s_cbranch_execz" => {}
            "s_cbranch_scc0" | "s_cbranch_scc1" => scc_branch(block, branch)?,
            _ => return Err(unsupported(branch)),
        }
    }
    for block in &function.blocks {
        for inst in &block.insts {
            if is_wrexec(inst) {
                return Err(unsupported(inst));
            }
        }
    }
    Ok(())
}

/// P10's scc branch: the SCC is defined in this block by an `s_cmp_eq_u32`.
fn scc_branch(block: &ir::Block, branch: &ir::Inst) -> Result<(), ShaderError> {
    let Some(scc) = branch.read(Reg::Scc) else {
        return Err(unsupported(branch));
    };
    let Some(producer) = block
        .insts
        .iter()
        .find(|inst| inst.write(Reg::Scc) == Some(scc))
    else {
        return Err(unsupported(branch));
    };
    if producer.name() != "s_cmp_eq_u32" {
        return Err(unsupported(producer));
    }
    Ok(())
}

/// Q4: every value read as a mask has one bit. The evaluator classifies and records domain
/// violations; this refuses at the first instruction that produced or read an invalid mask.
fn mask_domain(function: &ir::Function, masks: &mut Masks) -> Result<MaskMap, ShaderError> {
    let map = evaluate(function, masks)?;
    if let Some(inst) = first_invalid_read(&map, function) {
        return Err(unsupported(inst));
    }
    Ok(map)
}

/// Whether a plain bitwise operation works on masks: a mask destination, a VCC/EXEC source
/// operand, or a source or written value the evaluator classified as a mask.
fn touches_mask(inst: &ir::Inst, map: &MaskMap) -> bool {
    let destination_mask = inst.writes.iter().any(|&(reg, _)| is_mask_register(reg));
    let operand_mask = source_operands(inst).is_ok_and(|operands| {
        operands.iter().any(|&operand| {
            operand_register(operand).is_some_and(|code| matches!(code, 106 | 107 | 126 | 127))
        })
    });
    let value_mask = inst
        .reads
        .iter()
        .any(|&(_, value)| bit(map, value).is_some())
        || inst
            .writes
            .iter()
            .any(|&(_, value)| bit(map, value).is_some());
    destination_mask || operand_mask || value_mask
}

/// Q5: no whole-wave observation. A mask value read as data is refused at its reader, as is a
/// VCC/EXEC read outside a mask use, the SCC a mask operation or saveexec writes (carried through
/// SCC phis), and the VALU/DS forms that permute or read across lanes whatever their operands
/// are. The uniformity analysis is not consulted: a scalar it cannot bootstrap (a loop-carried
/// induction variable) is ordinary scalar work, not a mask.
fn whole_wave_readers(function: &ir::Function, map: &MaskMap) -> Result<(), ShaderError> {
    let scc = mask_derived_scc(function, map);
    for block in &function.blocks {
        for inst in &block.insts {
            if is_cross_lane(inst) {
                return Err(unsupported(inst));
            }
            if is_mask_consumer(inst, map) {
                continue;
            }
            for &(reg, value) in &inst.reads {
                if is_mask_register(reg)
                    || bit(map, value).is_some()
                    || (reg == Reg::Scc && scc.contains(&value))
                {
                    return Err(unsupported(inst));
                }
            }
        }
    }
    Ok(())
}

/// The mask operations Q5 exempts: saveexecs, wrexec forms, every VCC/EXEC branch, and a plain
/// bitwise operation that operates on a mask.
fn is_mask_consumer(inst: &ir::Inst, map: &MaskMap) -> bool {
    let name = inst.name();
    is_saveexec(inst)
        || is_wrexec(inst)
        || matches!(
            name,
            "s_cbranch_execz" | "s_cbranch_execnz" | "s_cbranch_vccz" | "s_cbranch_vccnz"
        )
        || (is_bitwise(name) && touches_mask(inst, map))
}

/// The VALU and DS forms that read or permute across lanes. They observe the whole wave whatever
/// their operands are, so stage two refuses them at the instruction.
fn is_cross_lane(inst: &ir::Inst) -> bool {
    matches!(
        inst.instr.encoding,
        Encoding::Vop1VopDpp8
            | Encoding::Vop1VopDpp16
            | Encoding::Vop2VopDpp8
            | Encoding::Vop2VopDpp16
    ) || matches!(
        inst.name(),
        "v_readlane_b32"
            | "v_readfirstlane_b32"
            | "ds_swizzle_b32"
            | "ds_permute_b32"
            | "ds_bpermute_b32"
    )
}

/// The SCC values a mask operation or saveexec writes, plus any SCC phi an incoming edge carries
/// one through. Reading one is a whole-wave "any lane set" observation.
fn mask_derived_scc(function: &ir::Function, map: &MaskMap) -> HashSet<Value> {
    let mut derived = HashSet::new();
    for block in &function.blocks {
        for inst in &block.insts {
            if let Some(value) = inst.write(Reg::Scc)
                && (is_saveexec(inst)
                    || is_wrexec(inst)
                    || (is_bitwise(inst.name()) && touches_mask(inst, map)))
            {
                derived.insert(value);
            }
        }
    }
    loop {
        let mut changed = false;
        for block in &function.blocks {
            for phi in &block.phis {
                if phi.reg == Reg::Scc && phi.args.iter().any(|arg| derived.contains(arg)) {
                    changed |= derived.insert(phi.value);
                }
            }
        }
        if !changed {
            break;
        }
    }
    derived
}

/// Q6: only `v_cmp`/`v_cmpx` with `eq, ne, lt, le, gt, ge` on `u32` or `i32`, in VOPC or VOP3
/// form. The shared [`plain_compare`] check refuses any other encoding or operand mode and any
/// source modifier the unmodified `icmp` would silently drop; the operand shape itself is not
/// restricted, since `Lowerer::operand` lowers VGPR, SGPR and constant sources alike.
fn compares(function: &ir::Function) -> Result<(), ShaderError> {
    for block in &function.blocks {
        for inst in &block.insts {
            let name = inst.name();
            if !name.starts_with("v_cmp") {
                continue;
            }
            let rest = name.strip_prefix("v_cmp").unwrap_or(name);
            let rest = rest.strip_prefix('x').unwrap_or(rest);
            if !matches!(
                rest,
                "_eq_u32"
                    | "_ne_u32"
                    | "_lt_u32"
                    | "_le_u32"
                    | "_gt_u32"
                    | "_ge_u32"
                    | "_eq_i32"
                    | "_ne_i32"
                    | "_lt_i32"
                    | "_le_i32"
                    | "_gt_i32"
                    | "_ge_i32"
            ) {
                return Err(unsupported(inst));
            }
            plain_compare(inst)?;
        }
    }
    Ok(())
}

/// Q7: no execz/execnz branch and no mask write other than the entry's EXEC input in a block on a
/// cycle.
fn acyclic(function: &ir::Function, map: &MaskMap) -> Result<(), ShaderError> {
    for (b, block) in function.blocks.iter().enumerate() {
        if !on_cycle(function, b) {
            continue;
        }
        if let Exit::Branch { .. } = block.exit
            && let Some(branch) = block.insts.last()
            && matches!(branch.name(), "s_cbranch_execz" | "s_cbranch_execnz")
        {
            return Err(unsupported(branch));
        }
        for inst in &block.insts {
            if is_mask_write(inst, map) {
                return Err(unsupported(inst));
            }
        }
    }
    Ok(())
}

/// Whether the instruction writes a mask value: a compare, a saveexec or wrexec, a write to
/// VCC/EXEC, or any written value the evaluator classified as a mask.
fn is_mask_write(inst: &ir::Inst, map: &MaskMap) -> bool {
    is_compare(inst)
        || is_saveexec(inst)
        || is_wrexec(inst)
        || inst
            .writes
            .iter()
            .any(|&(reg, value)| is_mask_register(reg) || bit(map, value).is_some())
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

/// Each block's immediate post-dominator, or `None` when it is the program's virtual exit (the
/// join of every `Exit::End`) or when no end is reachable (which P12 refuses).
fn post_dominators(function: &ir::Function) -> Vec<Option<usize>> {
    let n = function.blocks.len();
    let exit = n;
    // The reverse CFG: an edge u -> v for every original edge v -> u, with the virtual exit
    // reached from every end block.
    let mut successors: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
    let mut predecessors: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
    for (b, block) in function.blocks.iter().enumerate() {
        for successor in block.exit.successors() {
            successors[successor].push(b);
            predecessors[b].push(successor);
        }
        if matches!(block.exit, Exit::End) {
            successors[exit].push(b);
            predecessors[b].push(exit);
        }
    }
    let mut seen = vec![false; n + 1];
    let mut post = Vec::with_capacity(n + 1);
    let mut stack = vec![(exit, 0usize)];
    seen[exit] = true;
    while let Some(top) = stack.last_mut() {
        let (b, i) = *top;
        top.1 += 1;
        match successors[b].get(i) {
            Some(&next) if !seen[next] => {
                seen[next] = true;
                stack.push((next, 0));
            }
            Some(_) => {}
            None => {
                post.push(b);
                stack.pop();
            }
        }
    }
    let order: Vec<usize> = post.into_iter().rev().collect();
    let mut index = vec![usize::MAX; n + 1];
    for (i, &b) in order.iter().enumerate() {
        index[b] = i;
    }
    let mut idom = vec![usize::MAX; n + 1];
    idom[exit] = exit;
    let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
        while a != b {
            while index[a] > index[b] {
                a = idom[a];
            }
            while index[b] > index[a] {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order {
            if b == exit {
                continue;
            }
            let mut new = usize::MAX;
            for &p in &predecessors[b] {
                if idom[p] == usize::MAX {
                    continue;
                }
                new = if new == usize::MAX {
                    p
                } else {
                    intersect(&idom, p, new)
                };
            }
            if new != usize::MAX && idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    (0..n)
        .map(|b| (idom[b] != usize::MAX && idom[b] != exit).then_some(idom[b]))
        .collect()
}

/// Q8's divergent set: for every execz branch, the blocks on a path from its not-taken successor
/// to its immediate post-dominator, excluding that post-dominator (the branch itself is not on
/// such a path unless the branch is cyclic, which Q7 refuses).
fn divergent_blocks(function: &ir::Function, post_dominators: &[Option<usize>]) -> HashSet<usize> {
    let mut divergent = HashSet::new();
    for (b, block) in function.blocks.iter().enumerate() {
        let Exit::Branch { not_taken, .. } = block.exit else {
            continue;
        };
        let Some(branch) = block.insts.last() else {
            continue;
        };
        if branch.name() != "s_cbranch_execz" {
            continue;
        }
        let Some(join) = post_dominators[b] else {
            continue;
        };
        let mut seen = HashSet::new();
        let mut stack = vec![not_taken];
        while let Some(x) = stack.pop() {
            if x == join || x == b || !seen.insert(x) {
                continue;
            }
            divergent.insert(x);
            for successor in function.blocks[x].exit.successors() {
                stack.push(successor);
            }
        }
    }
    divergent
}

/// Q8: a divergent block may not run scalar work whose result is read outside the region, and
/// may not branch on the SCC. Mask operations are exempt: their per-lane values are the mask
/// algebra's, not a whole-wave observation.
fn divergent_scalars(
    function: &ir::Function,
    divergent: &HashSet<usize>,
    map: &MaskMap,
) -> Result<(), ShaderError> {
    let mut outside: HashSet<Value> = HashSet::new();
    for (b, block) in function.blocks.iter().enumerate() {
        if divergent.contains(&b) {
            continue;
        }
        for inst in &block.insts {
            for &(_, value) in inst
                .reads
                .iter()
                .chain(&inst.exec_mask)
                .chain(&inst.preserved)
            {
                outside.insert(value);
            }
        }
        for phi in &block.phis {
            for &arg in &phi.args {
                outside.insert(arg);
            }
        }
    }
    loop {
        let mut changed = false;
        for block in &function.blocks {
            for phi in &block.phis {
                if outside.contains(&phi.value) {
                    for &arg in &phi.args {
                        changed |= outside.insert(arg);
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    for (b, block) in function.blocks.iter().enumerate() {
        if !divergent.contains(&b) {
            continue;
        }
        for inst in &block.insts {
            if matches!(inst.name(), "s_cbranch_scc0" | "s_cbranch_scc1") {
                return Err(unsupported(inst));
            }
            if !is_scalar_or_smem(inst) || is_mask_operation(inst, map) {
                continue;
            }
            if inst
                .writes
                .iter()
                .any(|&(_, value)| outside.contains(&value))
            {
                return Err(unsupported(inst));
            }
        }
    }
    Ok(())
}

fn is_scalar_or_smem(inst: &ir::Inst) -> bool {
    matches!(
        inst.instr.encoding,
        Encoding::Sop1
            | Encoding::Sop1InstLiteral
            | Encoding::Sop2
            | Encoding::Sop2InstLiteral
            | Encoding::Sopc
            | Encoding::SopcInstLiteral
            | Encoding::Sopk
            | Encoding::SopkInstLiteral
            | Encoding::Smem
    )
}

/// A mask operation for Q8's exemption: a compare, a saveexec or wrexec, or a plain bitwise
/// operation that touches a mask. Other SALU work stays subject to the rule even when the
/// uniformity analysis calls its result per-lane.
fn is_mask_operation(inst: &ir::Inst, map: &MaskMap) -> bool {
    is_compare(inst)
        || is_saveexec(inst)
        || is_wrexec(inst)
        || (is_bitwise(inst.name()) && touches_mask(inst, map))
}

/// The bit of the EXEC mask an `s_cbranch_execz` reads, per branch block.
fn execz_bits(
    function: &ir::Function,
    map: &MaskMap,
) -> Result<HashMap<usize, MaskExpr>, ShaderError> {
    let mut bits = HashMap::new();
    for (b, block) in function.blocks.iter().enumerate() {
        let Exit::Branch { .. } = block.exit else {
            continue;
        };
        let Some(branch) = block.insts.last() else {
            continue;
        };
        if branch.name() != "s_cbranch_execz" {
            continue;
        }
        let mut found: Option<MaskExpr> = None;
        for &(reg, value) in &branch.reads {
            if !is_exec_dword(reg) {
                continue;
            }
            let bit = bit(map, value).ok_or_else(|| unsupported(branch))?;
            match found {
                None => found = Some(bit),
                Some(first) if first != bit => return Err(unsupported(branch)),
                _ => {}
            }
        }
        let Some(bit) = found else {
            return Err(unsupported(branch));
        };
        bits.insert(b, bit);
    }
    Ok(bits)
}

/// Each block's path condition: the condition true on every incoming path, i.e. the OR of the
/// incoming edge conditions — equivalently, the intersection of the bit sets each path knows
/// true. The entry is true; an ordinary edge and an execz taken edge carry the predecessor's
/// condition; an execz not-taken edge carries the predecessor's condition AND the branch's EXEC
/// bit. A join is that OR, never an AND: a bit only one incoming edge carries is not known at
/// the block. A least fixed point from false settles loops without claiming a bit a loop may not
/// carry.
fn path_conditions(
    function: &ir::Function,
    masks: &mut Masks,
    execz: &HashMap<usize, MaskExpr>,
) -> Result<Vec<MaskExpr>, ShaderError> {
    let fals = masks
        .fals()
        .map_err(|_| ShaderError::internal("a mask terminal was refused"))?;
    let mut conditions = vec![fals; function.blocks.len()];
    if let Some(entry) = conditions.first_mut() {
        *entry = masks
            .tru()
            .map_err(|_| ShaderError::internal("a mask terminal was refused"))?;
    }
    loop {
        let mut changed = false;
        for (b, block) in function.blocks.iter().enumerate() {
            if b == 0 {
                continue;
            }
            let mut next = fals;
            for &p in &block.preds {
                let mut edge = conditions[p];
                if let Some(&branch_bit) = execz.get(&p)
                    && matches!(function.blocks[p].exit, Exit::Branch { not_taken, .. } if not_taken == b)
                {
                    edge = masks
                        .and(edge, branch_bit)
                        .map_err(|_| unsupported_at(&function.blocks[p]))?;
                }
                next = masks
                    .or(next, edge)
                    .map_err(|_| unsupported_at(&function.blocks[p]))?;
            }
            if next != conditions[b] {
                conditions[b] = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    Ok(conditions)
}

/// Each instruction's guard: the bit of its `exec_mask`, or true when it has none. Q4 has
/// already refused a mask without one bit, so every `exec_mask` value has one here.
fn guards(
    function: &ir::Function,
    map: &MaskMap,
    masks: &Masks,
) -> Result<Vec<Vec<MaskExpr>>, ShaderError> {
    let tru = masks
        .tru()
        .map_err(|_| ShaderError::internal("a mask terminal was refused"))?;
    let mut rows = Vec::with_capacity(function.blocks.len());
    for block in &function.blocks {
        let mut row = Vec::with_capacity(block.insts.len());
        for inst in &block.insts {
            let guard = inst
                .exec_mask
                .iter()
                .find_map(|&(_, value)| bit(map, value))
                .unwrap_or(tru);
            row.push(guard);
        }
        rows.push(row);
    }
    Ok(rows)
}

/// The C4 stage two phi liveness: a phi is live when an instruction reads it through `reads`,
/// `exec_mask` or `preserved`, or as the reaching definition of a guarded destination (the
/// preserved value or the operand a destination also reads). Arguments of live phis are live.
/// Stage one's [`uniform`] liveness counts only operands, by design; an implicit mask read or a
/// masked-lane merge keeps a phi alive here.
pub(super) fn live_lane_phis(function: &ir::Function) -> HashSet<ir::Value> {
    let mut live: HashSet<ir::Value> = function
        .blocks
        .iter()
        .flat_map(|block| &block.insts)
        .flat_map(|inst| {
            inst.reads
                .iter()
                .chain(&inst.exec_mask)
                .chain(&inst.preserved)
                .map(|&(_, value)| value)
        })
        .collect();
    loop {
        let mut changed = false;
        for phi in function.blocks.iter().flat_map(|block| &block.phis) {
            if live.contains(&phi.value) {
                for &arg in &phi.args {
                    changed |= live.insert(arg);
                }
            }
        }
        if !changed {
            break;
        }
    }
    live
}

/// Q9: every live phi over a mask value has canonically equal incoming expressions. A mask has
/// one bit per invocation only when all its edges agree; the standard EXEC restore is accepted
/// because the phi edges agree and the following `s_or` absorbs the narrowed mask into the entry
/// one. A split phi is refused at its first reader.
fn mask_joins(function: &ir::Function, map: &MaskMap) -> Result<(), ShaderError> {
    let live = live_lane_phis(function);
    for block in &function.blocks {
        for phi in &block.phis {
            if !live.contains(&phi.value) || !is_mask_phi(phi, map) {
                continue;
            }
            let mut expected: Option<MaskExpr> = None;
            let mut equal = true;
            for &arg in &phi.args {
                let Some(expr) = bit(map, arg) else {
                    equal = false;
                    break;
                };
                match expected {
                    None => expected = Some(expr),
                    Some(first) if first != expr => {
                        equal = false;
                        break;
                    }
                    _ => {}
                }
            }
            if !equal {
                let reader = first_join_reader(function, phi.value)
                    .ok_or_else(|| ShaderError::internal("a live phi without a reader"))?;
                return Err(unsupported(reader));
            }
        }
    }
    Ok(())
}

/// A phi over a mask value: a mask register (VCC/EXEC), a value the evaluator called a mask, or
/// a phi with at least one mask-valued argument (a split phi whose edges do not agree).
fn is_mask_phi(phi: &ir::Phi, map: &MaskMap) -> bool {
    is_mask_register(phi.reg)
        || bit(map, phi.value).is_some()
        || phi.args.iter().any(|&arg| bit(map, arg).is_some())
}

/// The first instruction that reads `value`, following phi arguments: a mask merge may be read
/// only through another phi.
fn first_join_reader(function: &ir::Function, value: Value) -> Option<&ir::Inst> {
    let mut dependent: HashSet<Value> = HashSet::from([value]);
    loop {
        let mut changed = false;
        for block in &function.blocks {
            for phi in &block.phis {
                if phi.args.iter().any(|arg| dependent.contains(arg)) {
                    changed |= dependent.insert(phi.value);
                }
            }
        }
        if !changed {
            break;
        }
    }
    for block in &function.blocks {
        for inst in &block.insts {
            if inst
                .reads
                .iter()
                .chain(&inst.exec_mask)
                .chain(&inst.preserved)
                .any(|&(_, reader)| dependent.contains(&reader))
            {
                return Some(inst);
            }
        }
    }
    None
}

/// Q10: a global load or store whose guard its block's path condition does not imply, or that
/// sits in a divergent block, must name a lane-private static range. The guard implication runs
/// under the per-invocation fact that the entry EXEC bit is true (`Masks::implies_live`), so an
/// instruction guarded only by the entry EXEC is unconditional, not guarded; without the
/// cofactor a stage two program that reads EXEC first refuses every shared-address memory op.
/// The window base is SADDR 125 (`null`, zero); the high address dword is a `v_mov_b32` of the
/// window number (0 for loads, 1 for stores); the low address is `4 * v0 + constant`. Every
/// address producer must also have run for every lane the memory instruction runs for: the
/// site's path condition and EXEC guard must imply the producer's, or a storing lane reads the
/// producer's preserved value instead of the arithmetic result. Two proved lane-private stores
/// may not name intersecting group ranges, as in the hand path's `prove_memory`.
fn guarded_memory(
    function: &ir::Function,
    iface: &ComputeInterface,
    entry_exec: Option<Value>,
    masks: &mut Masks,
    conditions: &[MaskExpr],
    guards: &[Vec<MaskExpr>],
    divergent: &HashSet<usize>,
) -> Result<(), ShaderError> {
    let defs = definitions(function);
    let local_x = function
        .inputs
        .iter()
        .find(|&&(reg, _)| reg == Reg::V(0))
        .map(|&(_, value)| value);
    let lanes = u64::from(iface.threads[0]);
    let mut stores: Vec<(&ir::Inst, u64)> = Vec::new();
    for (b, block) in function.blocks.iter().enumerate() {
        for (index, inst) in block.insts.iter().enumerate() {
            let window = match inst.name() {
                "global_load_dword" => 0,
                "global_store_dword" => 1,
                _ => continue,
            };
            let guarded = divergent.contains(&b)
                || !masks.implies_live(entry_exec, conditions[b], guards[b][index]);
            if !guarded {
                continue;
            }
            let execution = masks
                .and(conditions[b], guards[b][index])
                .map_err(|_| unsupported(inst))?;
            let site = SiteGuards {
                masks,
                entry_exec,
                conditions,
                guards,
                execution,
            };
            let base = prove_memory_site(&defs, &site, local_x, lanes, inst, window)?;
            if window == 1 {
                stores.push((inst, base));
            }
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

/// The value each SSA value is written by, with its block and instruction index.
fn definitions(function: &ir::Function) -> HashMap<Value, (usize, usize, &ir::Inst)> {
    let mut defs = HashMap::new();
    for (block, body) in function.blocks.iter().enumerate() {
        for (index, inst) in body.insts.iter().enumerate() {
            for &(_, value) in &inst.writes {
                defs.entry(value).or_insert((block, index, inst));
            }
        }
    }
    defs
}

/// The execution condition of a memory instruction and the producer guards it must imply. The
/// condition is the block's path condition and the instruction's EXEC guard: a lane runs the
/// instruction only when it reaches the block and is active. A producer's value is its
/// arithmetic result only on the lanes it ran for; elsewhere the reader sees the preserved value.
struct SiteGuards<'a> {
    masks: &'a Masks,
    entry_exec: Option<Value>,
    conditions: &'a [MaskExpr],
    guards: &'a [Vec<MaskExpr>],
    execution: MaskExpr,
}

impl SiteGuards<'_> {
    /// Whether every invocation executing the memory instruction also executed `def`.
    fn implies_producer(&self, block: usize, index: usize) -> bool {
        self.masks
            .implies_live(self.entry_exec, self.execution, self.conditions[block])
            && self
                .masks
                .implies_live(self.entry_exec, self.execution, self.guards[block][index])
    }
}

/// The canonical affine dword address `base_bytes + 4 * local_x`, with the instruction's
/// non-negative 12-bit offset added and the whole group's range proved not to wrap.
fn prove_memory_site(
    defs: &HashMap<Value, (usize, usize, &ir::Inst)>,
    site: &SiteGuards<'_>,
    local_x: Option<Value>,
    lanes: u64,
    inst: &ir::Inst,
    window: u32,
) -> Result<u64, ShaderError> {
    if crate::lower::field(inst, "SADDR")? != 125 {
        return Err(unsupported(inst));
    }
    let addr = crate::lower::field(inst, "ADDR")? as u8;
    let Some(high_reg) = addr.checked_add(1) else {
        return Err(unsupported(inst));
    };
    let low = inst.read(Reg::V(addr)).ok_or_else(|| unsupported(inst))?;
    let high = inst
        .read(Reg::V(high_reg))
        .ok_or_else(|| unsupported(inst))?;

    let Some(&(block, index, window_inst)) = defs.get(&high) else {
        return Err(unsupported(inst));
    };
    if window_inst.name() != "v_mov_b32"
        || window_inst
            .instr
            .fields
            .source("SRC0")
            .and_then(constant_bits)
            != Some(window)
        || !site.implies_producer(block, index)
    {
        return Err(unsupported(inst));
    }

    let Some(mut base) = affine(defs, site, local_x, low) else {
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

/// The base byte offset of `value` when it is `4 * local_x` plus at most one constant add. Every
/// producer on the chain must have run for the lanes executing the memory instruction.
fn affine(
    defs: &HashMap<Value, (usize, usize, &ir::Inst)>,
    site: &SiteGuards<'_>,
    local_x: Option<Value>,
    value: Value,
) -> Option<u64> {
    let local_x = local_x?;
    let &(block, index, def) = defs.get(&value)?;
    if !site.implies_producer(block, index) {
        return None;
    }
    match def.name() {
        "v_lshlrev_b32" => {
            if def.instr.fields.source("SRC0").and_then(constant_bits) != Some(2)
                || def.instr.fields.get("VSRC1")? != 0
                || def.read(Reg::V(0)) != Some(local_x)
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
            let shifted = def.read(Reg::V(register))?;
            let (_, _, shift) = defs.get(&shifted)?;
            if shift.name() != "v_lshlrev_b32" {
                return None;
            }
            Some(affine(defs, site, Some(local_x), shifted)? + u64::from(constant))
        }
        _ => None,
    }
}

/// Q11: with more than one invocation, no global load or store sits in a block on a cycle.
fn memory_in_cycles(function: &ir::Function, iface: &ComputeInterface) -> Result<(), ShaderError> {
    if iface.threads == [1, 1, 1] {
        return Ok(());
    }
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
    Ok(())
}

/// A control-flow branch. It has no `exec_mask`, so it cannot satisfy `guard => branch_bit`,
/// and for a skipped lane it is control flow with no architectural effect; Q13 exempts it.
fn is_control_flow(inst: &ir::Inst) -> bool {
    matches!(
        inst.name(),
        "s_branch" | "s_cbranch_scc0" | "s_cbranch_scc1" | "s_cbranch_execz"
    )
}

/// Every value read by an instruction or phi in a block outside `region`, including values that
/// reach such a block through a phi. Q8 and Q13 share this read set; it is not a second
/// dominator analysis.
fn values_read_outside(function: &ir::Function, region: &HashSet<usize>) -> HashSet<Value> {
    let mut outside: HashSet<Value> = HashSet::new();
    for (b, block) in function.blocks.iter().enumerate() {
        if region.contains(&b) {
            continue;
        }
        for inst in &block.insts {
            for &(_, value) in inst
                .reads
                .iter()
                .chain(&inst.exec_mask)
                .chain(&inst.preserved)
            {
                outside.insert(value);
            }
        }
        for phi in &block.phis {
            for &arg in &phi.args {
                outside.insert(arg);
            }
        }
    }
    loop {
        let mut changed = false;
        for block in &function.blocks {
            for phi in &block.phis {
                if outside.contains(&phi.value) {
                    for &arg in &phi.args {
                        changed |= outside.insert(arg);
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    outside
}

/// The per-region data `region_local_salu_ok` reads: the function, the skipped blocks, the
/// values read outside them, and the mask proof it consults.
struct RegionContext<'a> {
    function: &'a ir::Function,
    region: &'a HashSet<usize>,
    outside: &'a HashSet<Value>,
    masks: &'a Masks,
    guards: &'a [Vec<MaskExpr>],
    map: &'a MaskMap,
}

/// A non-mask SALU in a skipped region is accepted only when it is an ordinary C3 scalar op
/// with no mask side effect, none of its SGPR/SCC writes is read outside the region, and every
/// reader inside the region is itself accepted by Q13. A higher-level SALU reader is checked by
/// the same rule recursively; a reader that writes EXEC must pass Q13's widening test.
fn region_local_salu_ok(
    context: &RegionContext<'_>,
    inst: &ir::Inst,
    branch_bit: MaskExpr,
    visiting: &mut HashSet<usize>,
) -> bool {
    if !crate::lower::is_scalar_alu(inst.name()) {
        return false;
    }
    if inst.writes.iter().any(|&(reg, _)| is_mask_register(reg)) {
        return false;
    }
    if inst
        .writes
        .iter()
        .any(|&(_, value)| context.outside.contains(&value))
    {
        return false;
    }
    if !visiting.insert(inst.pc) {
        return true;
    }
    let written: HashSet<Value> = inst.writes.iter().map(|&(_, value)| value).collect();
    for (b, block) in context.function.blocks.iter().enumerate() {
        if !context.region.contains(&b) {
            continue;
        }
        for phi in &block.phis {
            if phi.args.iter().any(|arg| written.contains(arg)) {
                return false;
            }
        }
        for (index, reader) in block.insts.iter().enumerate() {
            let reads_written = reader
                .reads
                .iter()
                .chain(&reader.exec_mask)
                .chain(&reader.preserved)
                .any(|&(_, value)| written.contains(&value));
            if !reads_written {
                continue;
            }
            if is_mask_operation(reader, context.map) || is_control_flow(reader) {
                continue;
            }
            if crate::lower::is_scalar_alu(reader.name())
                && !reader.writes.iter().any(|&(reg, _)| is_mask_register(reg))
            {
                if region_local_salu_ok(context, reader, branch_bit, visiting) {
                    continue;
                }
                return false;
            }
            if context.masks.implies(context.guards[b][index], branch_bit) {
                continue;
            }
            let mut any_exec = false;
            let mut exec_ok = true;
            for &(reg, value) in &reader.writes {
                if !is_exec_dword(reg) {
                    continue;
                }
                any_exec = true;
                let Some(written) = bit(context.map, value) else {
                    exec_ok = false;
                    break;
                };
                if !context.masks.implies(written, branch_bit) {
                    exec_ok = false;
                    break;
                }
            }
            if any_exec && exec_ok {
                continue;
            }
            return false;
        }
    }
    true
}

/// Q13: an execz skips only to its block's immediate post-dominator, and every instruction on
/// the skipped path carries a guard that implies the branch's EXEC bit. EXEC is not widened
/// before the target: a written EXEC mask that does not imply the branch bit is refused at the
/// branch. The restore that widens EXEC belongs in the target or after it.
fn execz_skips(
    function: &ir::Function,
    map: &MaskMap,
    masks: &Masks,
    guards: &[Vec<MaskExpr>],
    execz: &HashMap<usize, MaskExpr>,
    post_dominators: &[Option<usize>],
) -> Result<(), ShaderError> {
    for (b, block) in function.blocks.iter().enumerate() {
        let Some(&branch_bit) = execz.get(&b) else {
            continue;
        };
        let Exit::Branch { taken, not_taken } = block.exit else {
            continue;
        };
        let Some(branch) = block.insts.last() else {
            continue;
        };
        if post_dominators[b] != Some(taken) {
            return Err(unsupported(branch));
        }
        let mut seen = HashSet::new();
        let mut stack = vec![not_taken];
        while let Some(x) = stack.pop() {
            if x == taken || !seen.insert(x) {
                continue;
            }
            stack.extend(function.blocks[x].exit.successors());
        }
        let outside = values_read_outside(function, &seen);
        let context = RegionContext {
            function,
            region: &seen,
            outside: &outside,
            masks,
            guards,
            map,
        };
        for &x in &seen {
            for (index, inst) in function.blocks[x].insts.iter().enumerate() {
                // Mask operations are per-lane functions of the mask algebra: they need no
                // execution guard, which is also why Q8 exempts them. A branch has no
                // `exec_mask` and no effect for a skipped lane. A region-local SALU whose
                // result cannot be observed outside the region is accepted by the scalar
                // rule. Ordinary scalar work and every EXEC write are still checked.
                let mut visiting = HashSet::new();
                if !is_mask_operation(inst, map)
                    && !is_control_flow(inst)
                    && !masks.implies(guards[x][index], branch_bit)
                    && !region_local_salu_ok(&context, inst, branch_bit, &mut visiting)
                {
                    return Err(unsupported(branch));
                }
                for &(reg, value) in &inst.writes {
                    if !is_exec_dword(reg) {
                        continue;
                    }
                    let Some(written) = bit(map, value) else {
                        return Err(unsupported(branch));
                    };
                    if !masks.implies(written, branch_bit) {
                        return Err(unsupported(branch));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{Item, assemble};
    use super::*;

    use crate::generated::Encoding;
    use crate::generated::Opcode;
    use crate::isa::Instr;
    use crate::lower::test_support::{function, iface, literal_s_mov, mov_s, sop2, vop2, with};

    fn end() -> Instr {
        Instr::canonical(Opcode::SEndpgm)
    }

    fn opcode_of(mnemonic: &str) -> Opcode {
        *Opcode::ALL
            .iter()
            .find(|opcode| opcode.mnemonic() == mnemonic)
            .unwrap_or_else(|| panic!("no opcode named {mnemonic}"))
    }

    fn cmp_eq(a: u8, b: u8) -> Instr {
        with(
            Opcode::SCmpEqU32,
            &[("SSRC0", u32::from(a)), ("SSRC1", u32::from(b))],
        )
    }

    /// `s_and_saveexec_b{32,64} sD, sS`: save EXEC and narrow it by `sS`.
    fn saveexec(wave64: bool, dst: u8, src: u32) -> Instr {
        with(
            if wave64 {
                Opcode::SAndSaveexecB64
            } else {
                Opcode::SAndSaveexecB32
            },
            &[("SDST", u32::from(dst)), ("SSRC0", src)],
        )
    }

    /// `s_or_b{32,64} exec, exec, sD`: the standard EXEC restore.
    fn restore(wave64: bool, saved: u8) -> Instr {
        with(
            if wave64 {
                Opcode::SOrB64
            } else {
                Opcode::SOrB32
            },
            &[("SDST", 126), ("SSRC0", 126), ("SSRC1", u32::from(saved))],
        )
    }

    /// A VOPC compare writing VCC (`v_cmpx` writes EXEC instead).
    fn vopc_compare(opcode: Opcode, src0: u32, src1: u8) -> Instr {
        let mut instr = Instr::new(opcode, Encoding::Vopc);
        assert!(instr.fields.set("SRC0", src0));
        assert!(instr.fields.set("VSRC1", u32::from(src1)));
        instr
    }

    /// A VOP3 compare writing its mask to SGPR `dst`.
    fn vop3_compare(opcode: Opcode, dst: u8, a: u32, b: u32) -> Instr {
        let mut instr = Instr::new(opcode, Encoding::Vop3);
        for (name, value) in [("VDST", u32::from(dst)), ("SRC0", a), ("SRC1", b)] {
            assert!(instr.fields.set(name, value), "no field {name}");
        }
        instr
    }

    fn wave64() -> ComputeInterface {
        ComputeInterface {
            wave64: true,
            ..iface()
        }
    }

    /// The refusal `prove` gives; a proved program is a test failure.
    fn refusal(program: &[Instr], iface: &ComputeInterface) -> ShaderError {
        let function = function(program, iface);
        match prove(&function, iface) {
            Err(error) => error,
            Ok(_) => panic!("the program proved, expected a refusal"),
        }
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

    fn label_index(items: &[Item], name: &str) -> usize {
        items
            .iter()
            .position(|item| matches!(item, Item::Label(label) if *label == name))
            .unwrap_or_else(|| panic!("the fixture has the `{name}` label"))
    }

    fn branch_index(items: &[Item], opcode: Opcode) -> usize {
        items
            .iter()
            .position(|item| matches!(item, Item::Branch(branch, _) if *branch == opcode))
            .unwrap_or_else(|| panic!("the fixture has a `{}` branch", opcode.mnemonic()))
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

    /// The forward uniform diamond: the entry compares two inputs, the fall arm writes `v1 = 5`
    /// and jumps to the join, the branch target writes `v1 = 2` and falls into the join, and the
    /// join stores `v1`.
    fn diamond_items() -> Vec<Item> {
        vec![
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(crate::lower::test_support::mov_v(1, 130)),
            Item::Label("J"),
            Item::Inst(crate::lower::test_support::mov_v(4, 128)),
            Item::Inst(crate::lower::test_support::mov_v(5, 129)),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                4,
                1,
            )),
            Item::Inst(end()),
        ]
    }

    fn branch_diamond(opcode: Opcode) -> Vec<Instr> {
        let mut items = diamond_items();
        let at = branch_index(&items, Opcode::SCbranchScc1);
        items[at] = Item::Branch(opcode, "T");
        assemble(&items)
    }

    #[test]
    fn q1_an_irreducible_edge_is_malformed() {
        let items = diamond_items();
        let mut function = function(&assemble(&items), &iface());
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
        let error = match prove(&function, &iface()) {
            Err(error) => error,
            Ok(_) => panic!("the irreducible function proved"),
        };
        assert_eq!(
            error,
            ShaderError::Malformed {
                pc: function.blocks[target].pc,
                what: "an irreducible loop",
            }
        );
    }

    #[test]
    fn q2_m0_read_is_unsupported() {
        // 124 is M0 in an 8-bit scalar operand field; 254 names it only in a 9-bit VALU source,
        // which the decoder does not map.
        assert_eq!(
            refusal(&[mov_s(5, 124), end()], &iface()),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_mov_b32",
            }
        );
    }

    #[test]
    fn q2_vcc_as_a_mask_is_accepted() {
        let program = [
            vopc_compare(Opcode::VCmpEqU32, 128, 1),
            with(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 106)]),
            end(),
        ];
        let function = function(&program, &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "VCC is a mask source for a saveexec"
        );
    }

    #[test]
    fn q2_vcc_as_data_is_unsupported() {
        for (program, mnemonic) in [
            (
                vec![crate::lower::test_support::mov_v(1, 106), end()],
                "v_mov_b32",
            ),
            (vec![sop2(Opcode::SAddU32, 6, 106, 0), end()], "s_add_u32"),
            (
                vec![vopc_compare(Opcode::VCmpEqU32, 106, 1), end()],
                "v_cmp_eq_u32",
            ),
        ] {
            assert_eq!(
                refusal(&program, &iface()),
                ShaderError::Unsupported { pc: 0, mnemonic },
                "{mnemonic} reads VCC as data"
            );
        }
    }

    #[test]
    fn q3_execnz_is_unsupported() {
        let items = diamond_items();
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchScc1));
        let program = branch_diamond(Opcode::SCbranchExecnz);
        assert_eq!(
            refusal(&program, &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execnz",
            }
        );
    }

    #[test]
    fn q3_vccz_is_unsupported() {
        let items = diamond_items();
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchScc1));
        let program = branch_diamond(Opcode::SCbranchVccz);
        assert_eq!(
            refusal(&program, &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_vccz",
            }
        );
    }

    #[test]
    fn q3_wrexec_is_unsupported() {
        assert_eq!(
            refusal(
                &[
                    with(Opcode::SAndn1WrexecB32, &[("SDST", 8), ("SSRC0", 5)]),
                    end(),
                ],
                &iface()
            ),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_andn1_wrexec_b32",
            }
        );
    }

    #[test]
    fn q4_a_lane_indexed_constant_mask_is_unsupported() {
        assert_eq!(
            refusal(
                &[
                    with(Opcode::SAndSaveexecB32, &[("SDST", 5), ("SSRC0", 130)]),
                    end(),
                ],
                &iface()
            ),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_and_saveexec_b32",
            }
        );
    }

    #[test]
    fn q4_a_b32_op_on_one_half_of_a_wave64_mask_is_unsupported() {
        let program = [
            vopc_compare(Opcode::VCmpEqU32, 128, 1),
            with(
                Opcode::SAndB32,
                &[("SDST", 5), ("SSRC0", 106), ("SSRC1", 126)],
            ),
            end(),
        ];
        assert_eq!(
            refusal(&program, &wave64()),
            ShaderError::Unsupported {
                pc: 1,
                mnemonic: "s_and_b32",
            }
        );
    }

    /// A wave64 diamond whose join carries an EXEC pair: the fall arm narrows EXEC to `e & c`,
    /// the branch target leaves it at the entry value. The vector move after the join reads the
    /// split pair as its mask.
    #[test]
    fn q4_unequal_wave64_halves_are_unsupported() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Inst(with(
                Opcode::SAndSaveexecB64,
                &[("SDST", 8), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(mov_s(8, 0)),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("J"),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, items.len() - 2);
        assert_eq!(
            refusal(&assemble(&items), &wave64()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            }
        );
    }

    #[test]
    fn q5_s_bcnt1_of_exec_is_unsupported() {
        assert_eq!(
            refusal(
                &[
                    with(Opcode::SBcnt1I32B32, &[("SDST", 5), ("SSRC0", 126)]),
                    end(),
                ],
                &iface()
            ),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_bcnt1_i32_b32",
            }
        );
    }

    #[test]
    fn q5_a_mask_as_store_data_is_unsupported() {
        // The store's scalar source is the only store operand the IR lets a mask reach: a
        // `global_store_dword` stores VGPR data, and its scalar base address is EXEC here.
        assert_eq!(
            refusal(
                &[
                    with(
                        Opcode::GlobalStoreDword,
                        &[("ADDR", 4), ("DATA", 2), ("SADDR", 126), ("OFFSET", 0)],
                    ),
                    end(),
                ],
                &iface()
            ),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn q5_s_cselect_on_saveexec_scc_is_unsupported() {
        assert_eq!(
            refusal(
                &[
                    vopc_compare(Opcode::VCmpEqU32, 128, 1),
                    with(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 106)],),
                    with(
                        Opcode::SCselectB32,
                        &[("SDST", 9), ("SSRC0", 0), ("SSRC1", 1)]
                    ),
                    end(),
                ],
                &iface()
            ),
            ShaderError::Unsupported {
                pc: 2,
                mnemonic: "s_cselect_b32",
            }
        );
    }

    #[test]
    fn q5_s_add_of_a_saveexec_destination_is_unsupported() {
        // `s_and_saveexec_b32 s8, vcc` leaves s8 as the old EXEC mask. Reading it as an ordinary
        // scalar operand is a whole-wave value read as data; Q5's direct mask-map check must
        // refuse it, without consulting `ir::uniformity`.
        let program = [
            vopc_compare(Opcode::VCmpEqU32, 128, 1),
            with(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 106)]),
            sop2(Opcode::SAddU32, 9, 8, 0),
            end(),
        ];
        assert_eq!(
            refusal(&program, &iface()),
            ShaderError::Unsupported {
                pc: 2,
                mnemonic: "s_add_u32",
            }
        );
    }

    #[test]
    fn q5_a_compare_on_a_mask_is_unsupported() {
        // `v_cmp_eq_u32 vcc, s8, v1` reads a saveexec result as data. The compare's own EXEC is
        // the implicit `exec_mask`, not an operand, so it stays allowed.
        let program = [
            vopc_compare(Opcode::VCmpEqU32, 128, 1),
            with(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 106)]),
            vopc_compare(Opcode::VCmpEqU32, 8, 1),
            end(),
        ];
        assert_eq!(
            refusal(&program, &iface()),
            ShaderError::Unsupported {
                pc: 2,
                mnemonic: "v_cmp_eq_u32",
            }
        );
    }

    #[test]
    fn q5_a_dpp_move_is_unsupported() {
        // `v_mov_b32 v1, v0 dpp16` permutes across lanes: a whole-wave observation even though
        // no mask reaches it.
        let mut dpp = Instr::new(Opcode::VMovB32, Encoding::Vop1VopDpp16);
        assert!(dpp.fields.set("SRC0", 0xfa));
        assert!(dpp.fields.set("VSRC0", 0));
        assert!(dpp.fields.set("VDST", 1));
        assert_eq!(
            refusal(&[dpp, end()], &iface()),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "v_mov_b32",
            }
        );
    }

    #[test]
    fn q5_v_readlane_is_unsupported() {
        let readlane = with(
            Opcode::VReadlaneB32,
            &[("VDST", 5), ("SRC0", 256), ("SRC1", 0)],
        );
        assert_eq!(
            refusal(&[readlane, end()], &iface()),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "v_readlane_b32",
            }
        );
    }

    #[test]
    fn q5_v_readfirstlane_is_unsupported() {
        let readfirst = with(Opcode::VReadfirstlaneB32, &[("VDST", 5), ("SRC0", 256)]);
        assert_eq!(
            refusal(&[readfirst, end()], &iface()),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "v_readfirstlane_b32",
            }
        );
    }

    #[test]
    fn q5_ds_swizzle_is_unsupported() {
        let swizzle = with(Opcode::DsSwizzleB32, &[("ADDR", 0), ("VDST", 1)]);
        assert_eq!(
            refusal(&[swizzle, end()], &iface()),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "ds_swizzle_b32",
            }
        );
    }

    /// A counted loop whose induction variable is a loop-carried scalar: no mask is involved,
    /// so stage two must prove it even though the uniformity analysis cannot bootstrap the phi.
    #[test]
    fn a_mask_free_uniform_loop_is_proved() {
        let items = vec![
            Item::Inst(mov_s(6, 0)),
            Item::Label("header"),
            Item::Inst(cmp_eq(6, 1)),
            Item::Branch(Opcode::SCbranchScc1, "exit"),
            Item::Inst(sop2(Opcode::SAddU32, 6, 6, 0)),
            Item::Branch(Opcode::SBranch, "header"),
            Item::Label("exit"),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "a mask-free counted loop is not a whole-wave observation"
        );
    }

    #[test]
    fn q6_lt_f32_compare_is_unsupported() {
        assert_eq!(
            refusal(&[vopc_compare(Opcode::VCmpLtF32, 128, 1), end()], &iface()),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "v_cmp_lt_f32",
            }
        );
    }

    #[test]
    fn q6_a_modified_compare_is_unsupported() {
        // A VOP3 compare carrying a source modifier would lower to an unmodified `icmp`: the
        // modifier would be silently dropped. Q6 must run the shared plain-compare check over
        // every modifier name, not just match the mnemonic.
        for name in ["ABS", "CLAMP", "NEG", "OMOD", "OP_SEL"] {
            let mut compare = vop3_compare(Opcode::VCmpLtI32, 8, 256, 128);
            assert!(compare.fields.set(name, 1), "v_cmp_lt_i32 declares {name}");
            assert_eq!(
                refusal(&[compare, end()], &iface()),
                ShaderError::Unsupported {
                    pc: 0,
                    mnemonic: "v_cmp_lt_i32",
                },
                "the `{name}` modifier"
            );
        }
    }

    #[test]
    fn q6_each_integer_compare_is_accepted() {
        for predicate in ["eq", "ne", "lt", "le", "gt", "ge"] {
            for ty in ["u32", "i32"] {
                let mnemonic = format!("v_cmp_{predicate}_{ty}");
                let opcode = opcode_of(&mnemonic);
                for program in [
                    vec![vopc_compare(opcode, 128, 1), end()],
                    vec![vop3_compare(opcode, 8, 0, 1), end()],
                ] {
                    let function = function(&program, &iface());
                    assert!(
                        prove(&function, &iface()).is_ok(),
                        "{mnemonic} in its encoded form is a stage two compare"
                    );
                }
            }
        }
    }

    #[test]
    fn q6_a_two_vgpr_compare_is_accepted() {
        // `v_cmp_eq_u32 vcc, v0, v1`: Q6 restricts only the predicate, type and encoding, so a
        // compare of two VGPRs (which the hand path's lane/constant shape refuses) is accepted.
        let program = [vopc_compare(Opcode::VCmpEqU32, 256, 1), end()];
        let function = function(&program, &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "Q6 does not restrict the compare's operand shape"
        );
    }

    /// A loop with no scalar work of its own whose body writes a mask: Q7 refuses the write.
    #[test]
    fn q7_a_mask_write_on_a_cycle_is_unsupported() {
        let items = vec![
            Item::Inst(mov_s(6, 0)),
            Item::Label("header"),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "exit"),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Branch(Opcode::SBranch, "header"),
            Item::Label("exit"),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 4);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_cmp_eq_u32",
            }
        );
    }

    #[test]
    fn q7_a_data_write_to_exec_on_a_cycle_is_unsupported() {
        // `s_mov_b32 exec_lo, s0` puts an entry scalar into the mask inside a loop.
        let items = vec![
            Item::Branch(Opcode::SBranch, "header"),
            Item::Label("header"),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 126), ("SSRC0", 0)])),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "exit"),
            Item::Branch(Opcode::SBranch, "header"),
            Item::Label("exit"),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 2);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_mov_b32",
            }
        );
    }

    #[test]
    fn q8_salu_in_a_divergent_block_read_after_the_join_is_unsupported() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Branch(Opcode::SCbranchExecz, "T"),
            Item::Branch(Opcode::SBranch, "M"),
            Item::Label("M"),
            Item::Inst(sop2(Opcode::SAddU32, 6, 0, 1)),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("J"),
            Item::Inst(sop2(Opcode::SAddU32, 7, 6, 2)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 4);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_add_u32",
            }
        );
    }

    #[test]
    fn q8_scc_branch_in_a_divergent_block_is_unsupported() {
        // The EXEC write makes the branch bit true, so Q13 needs no guard on the scalar work
        // in the skipped region. The execz target is the join, its block's immediate
        // post-dominator, so Q13(a) passes and Q13(b) exempts the control-flow branches;
        // only Q8 refuses the SCC branch.
        let items = vec![
            Item::Inst(mov_s(126, 193)),
            Item::Branch(Opcode::SCbranchExecz, "J"),
            Item::Branch(Opcode::SBranch, "M"),
            Item::Label("M"),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "X"),
            Item::Label("Y"),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("X"),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("J"),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 5);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_scc1",
            }
        );
    }

    #[test]
    fn q9_a_join_with_unequal_mask_edges_is_unsupported() {
        // The join merges a VCC-sourced mask with a scalar zero. Its first reader is a vector
        // move that reads the mask as data, which Q5's mask test cannot see: the value has no
        // single bit. Q9 owns the join.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 5), ("SSRC0", 106)])),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(mov_s(5, 128)),
            Item::Label("J"),
            Item::Inst(crate::lower::test_support::mov_v(1, 5)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 8);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            }
        );
    }

    #[test]
    fn q9_absorbed_restore_is_accepted() {
        // The LLVM if shape: `s_and_saveexec` narrows EXEC, `s_xor` computes the complement in
        // the saved register, and `s_or exec, exec, saved` restores. Both arms reach the target
        // with the same EXEC value, so the IR's trivial-phi removal collapses the join and Q9
        // sees no mask phi here; the restore's `(e & c) | (e & ~c) = e` absorption is pinned in
        // `mask.rs`.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Inst(with(
                Opcode::SXorB32,
                &[("SDST", 5), ("SSRC0", 126), ("SSRC1", 5)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Label("END"),
            Item::Inst(with(
                Opcode::SOrB32,
                &[("SDST", 126), ("SSRC0", 126), ("SSRC1", 5)],
            )),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "the absorbed EXEC restore is a canonical mask join"
        );
    }

    #[test]
    fn q9_an_exec_phi_read_only_by_exec_mask_is_checked() {
        // The join's EXEC phi is read only as the next instruction's implicit mask. Stage one's
        // `live_phis` would call it dead; `live_lane_phis` must keep it, and Q4 refuses the
        // split mask at the reader.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 126), ("SSRC0", 5)])),
            Item::Label("J"),
            Item::Inst(crate::lower::test_support::mov_v(1, 128)),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        let join = labelled(&function, &items, "J");
        let phi = function.blocks[join]
            .phis
            .iter()
            .find(|phi| phi.reg == Reg::S(126))
            .expect("the join merges EXEC");
        assert!(
            live_lane_phis(&function).contains(&phi.value),
            "an EXEC phi read only through exec_mask is live"
        );
        let pc = item_pc(&items, 8);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            }
        );
    }

    #[test]
    fn q9_a_wave64_pair_with_unequal_edges_is_unsupported() {
        // The fall arm leaves the saved pair at the entry mask; the taken arm narrows it to
        // `e & c`. Each edge's two dwords agree, so Q4 accepts every definition, but the join
        // phi has no single expression: Q9 refuses at the instruction that reads the pair as
        // data.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB64,
                &[("SDST", 8), ("SSRC0", 106)],
            )),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(with(
                Opcode::SAndB64,
                &[("SDST", 8), ("SSRC0", 126), ("SSRC1", 8)],
            )),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("J"),
            Item::Inst(sop2(Opcode::SAddU32, 10, 8, 0)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 9);
        assert_eq!(
            refusal(&assemble(&items), &wave64()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_add_u32",
            }
        );
    }

    #[test]
    fn q10_a_shared_store_address_under_a_guard_is_unsupported() {
        // The store sits in the execz's skipped region, so Q10 proves its address. It names
        // window 1 through the high dword, but its low dword is a constant move, not
        // `4 * v0 + constant`: `affine` refuses the shared (non-v0-indexed) range.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::mov_v(1, 128)),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(crate::lower::test_support::mov_v(3, 129)),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                2,
                1,
            )),
            Item::Label("END"),
            Item::Inst(with(
                Opcode::SOrB32,
                &[("SDST", 126), ("SSRC0", 126), ("SSRC1", 5)],
            )),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 6);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn q10_a_guarded_store_after_an_execz_join_is_unsupported() {
        // The store sits in the execz's target, not in the skipped region, so only the guard
        // implication makes Q10 prove it. The block is reached from the taken edge, whose
        // condition is the entry's (true), and from the region (`e & c`); the join is their OR,
        // true, which does not imply the store's guard `e & c`. Joining with AND would call
        // the guard implied and leave a skipped lane storing at a shared address.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "T"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Label("T"),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(crate::lower::test_support::mov_v(3, 129)),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                2,
                1,
            )),
            Item::Inst(with(
                Opcode::SOrB32,
                &[("SDST", 126), ("SSRC0", 126), ("SSRC1", 5)],
            )),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 7);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn q10_a_non_divergent_guarded_store_with_a_constant_address_is_unsupported() {
        // No branch: the block's path condition is the entry's, true, while the store's guard is
        // `e & c` after the saveexec. Q10 must test `condition => guard`, not the reverse.
        let items = vec![
            Item::Inst(crate::lower::test_support::mov_v(1, 128)),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(crate::lower::test_support::mov_v(3, 129)),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                2,
                1,
            )),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 5);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn q10_a_non_divergent_guarded_store_with_a_v0_address_is_accepted() {
        let items = vec![
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)),
            Item::Inst(vop2(Opcode::VAddNcU32, 3, 192, 2)),
            Item::Inst(crate::lower::test_support::mov_v(4, 129)),
            Item::Inst(crate::lower::test_support::mov_v(1, 128)),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                3,
                1,
            )),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "a guarded store with a lane-private address is accepted without divergence"
        );
    }

    #[test]
    fn q10_an_unguarded_shared_store_is_accepted() {
        // The store's guard is the entry EXEC, true for every invocation, so Q10 does not
        // apply: its constant shared address needs no lane-private range. The compare keeps
        // the program on stage two.
        let items = vec![
            Item::Inst(crate::lower::test_support::mov_v(1, 128)),
            Item::Inst(crate::lower::test_support::mov_v(2, 128)),
            Item::Inst(crate::lower::test_support::mov_v(3, 129)),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                2,
                1,
            )),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "an unconditional shared store is outside Q10"
        );
    }

    #[test]
    fn q10_intersecting_lane_private_store_ranges_are_refused() {
        // Both stores are lane-private, but their group ranges `[4 * v0 + 64, ...]` overlap:
        // the hand path's intersecting-range check (control_flow.rs) carries over.
        let items = vec![
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)),
            Item::Inst(vop2(Opcode::VAddNcU32, 3, 192, 2)),
            Item::Inst(crate::lower::test_support::mov_v(4, 129)),
            Item::Inst(crate::lower::test_support::mov_v(1, 128)),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                3,
                1,
            )),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                3,
                1,
            )),
            Item::Label("END"),
            Item::Inst(with(
                Opcode::SOrB32,
                &[("SDST", 126), ("SSRC0", 126), ("SSRC1", 5)],
            )),
            Item::Inst(end()),
        ];
        let iface = ComputeInterface {
            threads: [8, 1, 1],
            ..iface()
        };
        let pc = item_pc(&items, 8);
        assert_eq!(
            refusal(&assemble(&items), &iface),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn q10_a_v0_indexed_guarded_store_is_accepted() {
        // The store sits in the execz's skipped region under `e & c`, so Q10 applies: its
        // address is the lane-private `4 * v0 + 64` in window 1, the high dword a window move.
        let items = vec![
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)),
            Item::Inst(vop2(Opcode::VAddNcU32, 3, 192, 2)),
            Item::Inst(crate::lower::test_support::mov_v(4, 129)),
            Item::Inst(crate::lower::test_support::mov_v(1, 128)),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                3,
                1,
            )),
            Item::Label("END"),
            Item::Inst(with(
                Opcode::SOrB32,
                &[("SDST", 126), ("SSRC0", 126), ("SSRC1", 5)],
            )),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "a guarded v0-indexed store is lane-private"
        );
    }

    #[test]
    fn q10_a_store_through_an_address_producer_guarded_elsewhere_is_unsupported() {
        // `v2 = 4 * v0` runs only under lane 0's mask; the store runs only under lane 1's.
        // On lane 1 the store reads v2's preserved value, so the address proof may not use the
        // arithmetic result. Q10 refuses at the store.
        let items = vec![
            Item::Inst(crate::lower::test_support::mov_v(2, 128)), // preserved v2 = 0
            Item::Inst(crate::lower::test_support::mov_v(3, 129)), // window 1
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),   // lane 0: v1 == 0
            Item::Inst(saveexec(false, 5, 106)),
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)), // v2 = 4 * v0, lane 0
            Item::Inst(restore(false, 5)),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 129, 1)), // lane 1: v1 == 1
            Item::Inst(saveexec(false, 6, 106)),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                2,
                1,
            )),
            Item::Inst(restore(false, 6)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 8);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn q10_a_store_through_a_window_producer_guarded_elsewhere_is_unsupported() {
        // The low address runs under the store's mask, but the high window dword was written
        // under lane 0's mask. On lane 1 the window read is the preserved value, so the site
        // may not use it. Q10 refuses at the store.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)), // lane 0: v1 == 0
            Item::Inst(saveexec(false, 5, 106)),
            Item::Inst(crate::lower::test_support::mov_v(3, 129)), // window 1, lane 0
            Item::Inst(restore(false, 5)),
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 129, 1)), // lane 1: v1 == 1
            Item::Inst(saveexec(false, 6, 106)),
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)), // v2 = 4 * v0
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                2,
                1,
            )),
            Item::Inst(restore(false, 6)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, 7);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn q10_a_store_under_its_address_producer_guard_is_accepted() {
        // The address producers run under the store's own `e & c` mask, so every storing lane
        // sees the computed address rather than a preserved value.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 129, 1)), // v1 == 1
            Item::Inst(saveexec(false, 5, 106)),
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)), // v2 = 4 * v0
            Item::Inst(crate::lower::test_support::mov_v(3, 129)), // window 1
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalStoreDword,
                2,
                1,
            )),
            Item::Inst(restore(false, 5)),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "an address computed under the store's guard is lane-private"
        );
    }

    #[test]
    fn q11_memory_in_a_loop_with_eight_invocations_is_unsupported() {
        let items = vec![
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)),
            Item::Inst(vop2(Opcode::VAddNcU32, 3, 192, 2)),
            Item::Inst(crate::lower::test_support::mov_v(4, 128)),
            Item::Inst(mov_s(6, 128)),
            Item::Label("header"),
            Item::Inst(cmp_eq(6, 1)),
            Item::Branch(Opcode::SCbranchScc1, "exit"),
            Item::Inst(crate::lower::test_support::global(
                Opcode::GlobalLoadDword,
                3,
                1,
            )),
            Item::Inst(sop2(Opcode::SAddU32, 6, 6, 129)),
            Item::Branch(Opcode::SBranch, "header"),
            Item::Label("exit"),
            Item::Inst(end()),
        ];
        let iface = ComputeInterface {
            threads: [8, 1, 1],
            ..iface()
        };
        let pc = item_pc(&items, 7);
        assert_eq!(
            refusal(&assemble(&items), &iface),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_load_dword",
            }
        );
    }

    #[test]
    fn q12_a_spin_beside_an_end_is_refused() {
        let items = vec![
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "spin"),
            Item::Inst(end()),
            Item::Label("spin"),
            Item::Inst(sop2(Opcode::SAddU32, 6, 0, 1)),
            Item::Branch(Opcode::SBranch, "spin"),
        ];
        let pc = item_pc(&items, 5);
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_branch",
            }
        );
    }

    #[test]
    fn q13_execz_to_a_second_end_block_is_unsupported() {
        // The target is one of two end blocks, so the program's common post-dominator is the
        // virtual exit and Q13(a) refuses at the branch. The not-taken region holds no branch
        // and no EXEC widening; its terminator is also refused by Q13(b), which is why the
        // isolated (a) control below replaces the post-dominator table instead.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "OTHER"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Inst(end()),
            Item::Label("OTHER"),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchExecz));
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execz",
            }
        );
    }

    #[test]
    fn q13_execz_target_not_the_post_dominator_is_unsupported() {
        // A valid early-out skip whose target is the post-dominator. Handing the check a table
        // that does not name the target isolates Q13(a) from (b): a real program whose
        // not-taken path misses the target ends in `s_endpgm`, which (b) refuses too, so no
        // end-to-end fixture can make (a) the only refusal.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Inst(crate::lower::test_support::mov_v(2, 130)),
            Item::Label("END"),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        let branch = function
            .blocks
            .iter()
            .position(|block| matches!(block.exit, Exit::Branch { .. }))
            .expect("the fixture branches");
        let Exit::Branch { taken, .. } = function.blocks[branch].exit else {
            panic!("the fixture branches");
        };
        let mut post_dominators = post_dominators(&function);
        assert_eq!(
            post_dominators[branch],
            Some(taken),
            "the fixture joins at its target"
        );
        post_dominators[branch] = None;
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("the fixture's masks evaluate");
        let execz = execz_bits(&function, &map).expect("the fixture has the branch bit");
        let guards = guards(&function, &map, &masks).expect("the fixture's guards read");
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchExecz));
        assert_eq!(
            execz_skips(&function, &map, &masks, &guards, &execz, &post_dominators)
                .expect_err("a target that is not the post-dominator is refused"),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execz",
            }
        );
    }

    #[test]
    fn q13_exec_widened_before_the_target_is_unsupported() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 126), ("SSRC0", 5)])),
            Item::Label("END"),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchExecz));
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execz",
            }
        );
    }

    #[test]
    fn q13_a_region_local_salu_in_a_skipped_region_is_accepted() {
        // The ordinary compiler if-body: a scalar constant is materialized in the skipped
        // region and used only by the guarded VALU there. The SALU has no exec_mask, but its
        // result is unobservable outside the region, so Q13 accepts it.
        for wide in [false, true] {
            let iface = if wide { wave64() } else { iface() };
            let items = vec![
                Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
                Item::Inst(saveexec(wide, 8, 106)),
                Item::Branch(Opcode::SCbranchExecz, "END"),
                Item::Inst(literal_s_mov(4, 0x100)),
                Item::Inst(vop2(Opcode::VAddNcU32, 1, 4, 1)),
                Item::Label("END"),
                Item::Inst(restore(wide, 8)),
                Item::Inst(end()),
            ];
            let function = function(&assemble(&items), &iface);
            let result = prove(&function, &iface);
            assert!(
                result.is_ok(),
                "a region-local SALU if-body is accepted in wave64={wide}: {:?}",
                result.as_ref().err()
            );
        }
    }

    /// Runs Q13 alone: Q8 refuses the same post-join reads, so a direct call isolates the new
    /// region-local SALU conditions.
    fn execz_refusal(program: &[Instr], iface: &ComputeInterface) -> ShaderError {
        let function = function(program, iface);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("the fixture's masks evaluate");
        let execz = execz_bits(&function, &map).expect("the fixture has the branch bit");
        let guards = guards(&function, &map, &masks).expect("the fixture's guards read");
        let post_dominators = post_dominators(&function);
        execz_skips(&function, &map, &masks, &guards, &execz, &post_dominators)
            .expect_err("a region-local SALU read outside its region is refused")
    }

    #[test]
    fn q13_a_region_local_salu_read_after_the_join_is_unsupported() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(saveexec(false, 5, 106)),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(literal_s_mov(4, 0x100)),
            Item::Label("END"),
            Item::Inst(restore(false, 5)),
            Item::Inst(sop2(Opcode::SAddU32, 6, 4, 0)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchExecz));
        assert_eq!(
            execz_refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execz",
            },
            "the SALU result is read after the join"
        );
    }

    #[test]
    fn q13_an_scc_write_read_after_the_join_is_unsupported() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(saveexec(false, 5, 106)),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(sop2(Opcode::SAddU32, 4, 0, 1)),
            Item::Label("END"),
            Item::Inst(with(
                Opcode::SCselectB32,
                &[("SDST", 6), ("SSRC0", 0), ("SSRC1", 1)],
            )),
            Item::Inst(restore(false, 5)),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchExecz));
        assert_eq!(
            execz_refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execz",
            },
            "the SALU SCC is read after the join"
        );
    }

    #[test]
    fn q13_an_unguarded_instruction_in_the_skipped_region_is_unsupported() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Inst(cmp_eq(0, 1)),
            Item::Label("END"),
            Item::Inst(end()),
        ];
        let pc = item_pc(&items, branch_index(&items, Opcode::SCbranchExecz));
        assert_eq!(
            refusal(&assemble(&items), &iface()),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execz",
            }
        );
    }

    #[test]
    fn q13_early_out_to_an_end_only_block_is_accepted() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Inst(crate::lower::test_support::mov_v(2, 130)),
            Item::Label("END"),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "an early-out execz to the end-only post-dominator is a skip"
        );
    }

    #[test]
    fn q13_a_nested_skip_in_the_skipped_region_is_accepted() {
        // The outer execz's skipped region holds an inner execz and an `s_branch`. Neither has
        // an exec_mask, so neither can satisfy `guard => branch_bit`; they are control flow
        // with no architectural effect for a skipped lane, and Q13 exempts them. The guarded
        // work on both paths still implies the outer bit.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(
                Opcode::SAndSaveexecB32,
                &[("SDST", 5), ("SSRC0", 106)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "OUTER"),
            Item::Inst(crate::lower::test_support::mov_v(1, 133)),
            Item::Branch(Opcode::SCbranchExecz, "OUTER"),
            Item::Inst(crate::lower::test_support::mov_v(2, 130)),
            Item::Branch(Opcode::SBranch, "OUTER"),
            Item::Label("OUTER"),
            Item::Inst(with(
                Opcode::SOrB32,
                &[("SDST", 126), ("SSRC0", 126), ("SSRC1", 5)],
            )),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "a nested skip is control flow, not unguarded work"
        );
    }

    #[test]
    fn q8_a_mask_op_in_a_divergent_block_is_exempt() {
        // The `s_and_b32` writes a mask value the join reads, but it is a mask operation, not
        // whole-wave scalar work. Both arms leave `s8` as the same canonical mask, so the join
        // is valid. The execz target is the join itself, as Q13 requires.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 8), ("SSRC0", 106)])),
            Item::Branch(Opcode::SCbranchExecz, "J"),
            Item::Inst(with(
                Opcode::SAndB32,
                &[("SDST", 8), ("SSRC0", 106), ("SSRC1", 106)],
            )),
            Item::Label("J"),
            Item::Inst(with(Opcode::SAndSaveexecB32, &[("SDST", 9), ("SSRC0", 8)])),
            Item::Inst(end()),
        ];
        let function = function(&assemble(&items), &iface());
        assert!(
            prove(&function, &iface()).is_ok(),
            "a mask operation in a divergent block is exempt from Q8"
        );
    }
}
