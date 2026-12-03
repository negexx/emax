//! The C4 stage two proof: rules Q1–Q8 before anything is emitted.
//!
//! Stage two lowers acyclic per-lane control flow. A DXIL invocation is one RDNA lane, so it
//! only needs its own bit of every mask; [`super::mask`] evaluates those bits symbolically.
//! This pass checks the rules the design fixes, in order, and refuses anything outside them
//! with a typed [`ShaderError`] at the instruction that breaks the rule. The rule table is
//! `docs/superpowers/specs/2026-12-02-phase1-c4-stage-two-design.md`.
//!
//! The proof also produces the data the later stages consume: the mask map, each block's path
//! condition, each instruction's guard, the divergent blocks and each block's immediate
//! post-dominator. They are real values here, not recomputed by the emitter.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use crate::error::ShaderError;
use crate::generated::Encoding;
use crate::ir::{self, Exit, Reg, Value};
use crate::isa::Operand;
use crate::lower::{ComputeInterface, unsupported};

use super::super::uniform;
use super::super::unsupported_at;
use super::mask::{MASK_NODE_CAP, MaskExpr, MaskMap, Masks, bit, evaluate};

/// What a proved stage two program hands its later stages.
pub(super) struct Proof {
    pub(super) masks: Masks,
    pub(super) mask_map: MaskMap,
    pub(super) conditions: Vec<MaskExpr>,
    pub(super) guards: Vec<Vec<MaskExpr>>,
    pub(super) execz: HashMap<usize, MaskExpr>,
    pub(super) divergent: HashSet<usize>,
    pub(super) post_dominators: Vec<Option<usize>>,
}

/// Proves Q1–Q8 of the design, in order, before anything is emitted.
pub(super) fn prove(
    function: &ir::Function,
    _iface: &ComputeInterface,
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

    let execz = execz_bits(function, &mask_map)?;
    let conditions = path_conditions(function, &mut masks, &execz)?;
    let guards = guards(function, &mask_map, &masks)?;
    Ok(Proof {
        masks,
        mask_map,
        conditions,
        guards,
        execz,
        divergent,
        post_dominators,
    })
}

const VCC_DWORDS: [u8; 2] = [106, 107];
const EXEC_DWORDS: [u8; 2] = [126, 127];

fn is_exec_dword(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if EXEC_DWORDS.contains(&code))
}

fn is_vcc_dword(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if VCC_DWORDS.contains(&code))
}

fn is_mask_register(reg: Reg) -> bool {
    is_exec_dword(reg) || is_vcc_dword(reg)
}

/// A register outside the user SGPRs and the two mask pairs: M0, a trap temporary, or a code
/// past the register file.
fn is_system_register(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if code >= 106 && !matches!(code, 106 | 107 | 126 | 127))
}

fn is_compare(inst: &ir::Inst) -> bool {
    inst.name().starts_with("v_cmp")
}

fn is_saveexec(inst: &ir::Inst) -> bool {
    inst.name().contains("saveexec")
}

fn is_wrexec(inst: &ir::Inst) -> bool {
    inst.name().contains("wrexec")
}

/// The plain bitwise scalar forms the mask algebra is built from, on either width.
fn is_bitwise(name: &str) -> bool {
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

/// A register-naming scalar operand, by the code [`Reg::S`] uses.
fn operand_register(operand: Operand) -> Option<u8> {
    match operand {
        Operand::Sgpr(code) => Some(code),
        Operand::Vcc => Some(106),
        Operand::VccHi => Some(107),
        Operand::Exec => Some(126),
        Operand::ExecHi => Some(127),
        _ => None,
    }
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

/// Q4: every value read as a mask evaluates to a mask value with one bit. The evaluator's typed
/// errors are the domain's refusals; the checks after it refuse a mask read whose wave64 halves
/// disagree, at the reader.
fn mask_domain(function: &ir::Function, masks: &mut Masks) -> Result<MaskMap, ShaderError> {
    let map = evaluate(function, masks)?;
    for block in &function.blocks {
        for inst in &block.insts {
            for &(reg, value) in &inst.exec_mask {
                if !is_exec_dword(reg) || bit(&map, value).is_none() {
                    return Err(unsupported(inst));
                }
            }
            if is_saveexec(inst) {
                check_mask_sources(inst, &map, true)?;
            } else if is_bitwise(inst.name()) && touches_mask(inst, &map) {
                check_mask_sources(inst, &map, false)?;
            }
            if matches!(inst.name(), "s_cbranch_execz" | "s_cbranch_execnz") {
                for &(reg, value) in &inst.reads {
                    if is_exec_dword(reg) && bit(&map, value).is_none() {
                        return Err(unsupported(inst));
                    }
                }
            }
        }
    }
    Ok(map)
}

/// Whether a bitwise operation touches a mask: a mask destination, a VCC/EXEC source operand,
/// or a source or written value the evaluator classified as a mask.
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

/// Every register source of a mask operation must have a single bit.
fn check_mask_sources(inst: &ir::Inst, map: &MaskMap, saveexec: bool) -> Result<(), ShaderError> {
    let operands: Vec<Operand> = if saveexec {
        inst.instr.fields.source("SSRC0").into_iter().collect()
    } else {
        source_operands(inst)?
    };
    for operand in operands {
        let Some(code) = operand_register(operand) else {
            continue;
        };
        let Some(value) = inst.read(Reg::S(code)) else {
            continue;
        };
        if bit(map, value).is_none() {
            return Err(unsupported(inst));
        }
    }
    Ok(())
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
/// form.
fn compares(function: &ir::Function) -> Result<(), ShaderError> {
    for block in &function.blocks {
        for inst in &block.insts {
            let name = inst.name();
            if !name.starts_with("v_cmp") {
                continue;
            }
            if !matches!(
                inst.instr.encoding,
                Encoding::Vopc
                    | Encoding::VopcInstLiteral
                    | Encoding::Vop3
                    | Encoding::Vop3InstLiteral
            ) {
                return Err(unsupported(inst));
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

/// Each block's path condition: true at the entry, kept along an ordinary edge, narrowed by the
/// branch's EXEC bit on an execz not-taken edge, and the conjunction of every incoming edge at a
/// join (a greatest fixed point, starting from true).
fn path_conditions(
    function: &ir::Function,
    masks: &mut Masks,
    execz: &HashMap<usize, MaskExpr>,
) -> Result<Vec<MaskExpr>, ShaderError> {
    let tru = masks
        .tru()
        .map_err(|_| ShaderError::internal("a mask terminal was refused"))?;
    let mut conditions = vec![tru; function.blocks.len()];
    loop {
        let mut changed = false;
        for (b, block) in function.blocks.iter().enumerate() {
            if b == 0 {
                continue;
            }
            let mut incoming: Option<MaskExpr> = None;
            for &p in &block.preds {
                let mut edge = conditions[p];
                if let Some(&branch_bit) = execz.get(&p)
                    && matches!(function.blocks[p].exit, Exit::Branch { not_taken, .. } if not_taken == b)
                {
                    edge = masks
                        .and(edge, branch_bit)
                        .map_err(|_| unsupported_at(&function.blocks[p]))?;
                }
                incoming = Some(match incoming {
                    None => edge,
                    Some(current) => masks
                        .and(current, edge)
                        .map_err(|_| unsupported_at(&function.blocks[p]))?,
                });
            }
            let next = incoming.unwrap_or(tru);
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

/// Each instruction's guard: the bit of its `exec_mask`, or true when it has none.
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
            let mut guard = None;
            for &(reg, value) in &inst.exec_mask {
                if !is_exec_dword(reg) {
                    return Err(unsupported(inst));
                }
                let bit = bit(map, value).ok_or_else(|| unsupported(inst))?;
                match guard {
                    None => guard = Some(bit),
                    Some(first) if first != bit => return Err(unsupported(inst)),
                    _ => {}
                }
            }
            row.push(guard.unwrap_or(tru));
        }
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::generated::Encoding;
    use crate::generated::Opcode;
    use crate::isa::Instr;
    use crate::lower::test_support::{function, iface, mov_s, sop2, with};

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
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Branch(Opcode::SCbranchExecz, "T"),
            Item::Branch(Opcode::SBranch, "M"),
            Item::Label("M"),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "X"),
            Item::Label("Y"),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("X"),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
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
    fn q8_a_mask_op_in_a_divergent_block_is_exempt() {
        // The `s_and_b32` writes a mask value the join reads, but it is a mask operation, not
        // whole-wave scalar work. Both arms leave `s8` as the same canonical mask, so the join
        // is valid.
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 8), ("SSRC0", 106)])),
            Item::Branch(Opcode::SCbranchExecz, "T"),
            Item::Inst(with(
                Opcode::SAndB32,
                &[("SDST", 8), ("SSRC0", 106), ("SSRC1", 106)],
            )),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Branch(Opcode::SBranch, "J"),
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
