//! The per-lane mask evaluator.
//!
//! Every RDNA lane mask is a bit per lane, and a DXIL invocation only needs its own bit. The
//! evaluator therefore treats each mask as a boolean function of two kinds of leaf: the entry
//! EXEC (the invocation is live) and each compare result. A reduced ordered BDD with a fixed
//! node cap makes equality and implication decidable: equal [`MaskExpr`] handles mean equal
//! functions.
//!
//! The VOPC row follows AMD's *"RDNA 2" Instruction Set Architecture Reference Guide*, section
//! 3.9 "Vector Compares: VCC and VCCZ" (printed pp. 19-20 of 283):
//!
//! ```text
//! V_CMP_* -> VCC[n] = EXEC[n] & (test passed for thread[n])
//! VCC is fully written; there are no partial mask updates.
//! ```
//!
//! so a compare result is `exec_bit & cmp`, with inactive lanes reading 0. The same section
//! says a vector compare has "the option of setting EXEC to the VCC value", which is
//! `v_cmpx`: it writes the same value to EXEC.
//!
//! The saveexec forms follow the SOP1 opcode table (printed pp. 116-121 of 283). Every one is
//! `D = EXEC; EXEC = S0 <op> EXEC`, with the operands in that order: for example
//! `S_ANDN1_SAVEEXEC_B32` is `EXEC_LO = ~S0.u32 & EXEC_LO`.
//!
//! Wave64 masks are two SSA dwords. Each dword gets its own expression, and a pair is valid
//! only when the halves are canonically equal at the definition and on every incoming edge of
//! the two dword phis. The width rule is symmetric: a mask-touching `_b32` form is valid only
//! in wave32 and a mask-touching `_b64` form only in wave64, because only wave64 has a second
//! half; a mismatch has no single bit and is marked invalid. A `_b64` data operation that never
//! touches a mask stays an ordinary scalar in wave32. [`first_invalid_read`] exposes the first
//! invalid use to Q4, which refuses it.

use std::collections::{HashMap, HashSet};

use crate::error::ShaderError;
use crate::ir::{self, Reg, Value};
use crate::isa::Operand;
use crate::lower::unsupported;

/// The most BDD nodes one [`Masks`] keeps, terminals excluded.
///
/// A real shader's mask algebra is far smaller than this; the cap turns a pathological program
/// into a typed refusal instead of unbounded work.
pub(super) const MASK_NODE_CAP: usize = 4096;

type NodeId = u32;

/// A canonical mask expression: equal handles mean equal boolean functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct MaskExpr(NodeId);

/// The node cap was reached while composing expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MaskCapExceeded;

#[derive(Debug, Clone, Copy)]
struct Node {
    var: u32,
    low: NodeId,
    high: NodeId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    And,
    Or,
    Xor,
}

/// The ordered BDD: terminals 0 (false) and 1 (true), then unique internal nodes.
pub(super) struct Masks {
    nodes: Vec<Node>,
    unique: HashMap<(u32, NodeId, NodeId), NodeId>,
    apply_cache: HashMap<(Op, NodeId, NodeId), NodeId>,
    not_cache: HashMap<NodeId, NodeId>,
    leaves: HashMap<Value, NodeId>,
    /// The SSA value each leaf variable names, in creation order.
    vars: Vec<Value>,
    next_leaf: u32,
    cap: usize,
}

impl Masks {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            nodes: vec![
                Node {
                    var: u32::MAX,
                    low: 0,
                    high: 0,
                },
                Node {
                    var: u32::MAX,
                    low: 1,
                    high: 1,
                },
            ],
            unique: HashMap::new(),
            apply_cache: HashMap::new(),
            not_cache: HashMap::new(),
            leaves: HashMap::new(),
            vars: Vec::new(),
            next_leaf: 0,
            cap,
        }
    }

    pub(super) fn tru(&self) -> Result<MaskExpr, MaskCapExceeded> {
        Ok(MaskExpr(1))
    }

    pub(super) fn fals(&self) -> Result<MaskExpr, MaskCapExceeded> {
        Ok(MaskExpr(0))
    }

    /// The leaf for `value`. Leaves are created in the order the caller asks for them; the
    /// evaluator asks for the entry EXEC first and then the compares in SSA order.
    pub(super) fn leaf(&mut self, value: Value) -> Result<MaskExpr, MaskCapExceeded> {
        if let Some(&node) = self.leaves.get(&value) {
            return Ok(MaskExpr(node));
        }
        let var = self.next_leaf;
        let node = self.mk(var, 0, 1)?;
        self.next_leaf = var + 1;
        self.leaves.insert(value, node);
        self.vars.push(value);
        Ok(MaskExpr(node))
    }

    /// The boolean an expression is, or `None` for an internal node.
    pub(super) fn terminal(&self, expr: MaskExpr) -> Option<bool> {
        match expr.0 {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// An internal node's decision leaf and its low/high children. The leaf is the SSA value
    /// [`evaluate`] gave that variable: the entry EXEC or a compare result. `None` for a
    /// terminal or a handle [`Masks`] did not create.
    pub(super) fn node(&self, expr: MaskExpr) -> Option<(Value, MaskExpr, MaskExpr)> {
        let node = self.nodes.get(expr.0 as usize)?;
        let value = *self.vars.get(node.var as usize)?;
        Some((value, MaskExpr(node.low), MaskExpr(node.high)))
    }

    pub(super) fn and(&mut self, a: MaskExpr, b: MaskExpr) -> Result<MaskExpr, MaskCapExceeded> {
        self.apply(Op::And, a.0, b.0).map(MaskExpr)
    }

    pub(super) fn or(&mut self, a: MaskExpr, b: MaskExpr) -> Result<MaskExpr, MaskCapExceeded> {
        self.apply(Op::Or, a.0, b.0).map(MaskExpr)
    }

    pub(super) fn xor(&mut self, a: MaskExpr, b: MaskExpr) -> Result<MaskExpr, MaskCapExceeded> {
        self.apply(Op::Xor, a.0, b.0).map(MaskExpr)
    }

    pub(super) fn not(&mut self, a: MaskExpr) -> Result<MaskExpr, MaskCapExceeded> {
        self.negate(a.0).map(MaskExpr)
    }

    /// Whether every assignment satisfying `a` satisfies `b`. This walks both BDDs and builds
    /// no nodes, so it cannot exceed the cap.
    pub(super) fn implies(&self, a: MaskExpr, b: MaskExpr) -> bool {
        let mut memo = HashMap::new();
        self.implies_node(None, a.0, b.0, &mut memo)
    }

    /// Whether `a` implies `b` for a live invocation, where the entry EXEC bit is true.
    ///
    /// `entry_exec` is the SSA value [`evaluate`] seeded as the entry-EXEC leaf, if the function
    /// reads EXEC before writing it. The proof keeps the symbolic form so equal expressions stay
    /// canonical; emission runs under the per-invocation fact. Without an entry-EXEC input there
    /// is nothing to fix, and the ordinary implication applies: the first leaf is a compare.
    pub(super) fn implies_live(&self, entry_exec: Option<Value>, a: MaskExpr, b: MaskExpr) -> bool {
        let Some(var) = entry_exec.and_then(|value| self.var_of(value)) else {
            return self.implies(a, b);
        };
        let mut memo = HashMap::new();
        self.implies_node(Some(var), a.0, b.0, &mut memo)
    }

    /// The BDD variable for an SSA value, when [`evaluate`] gave it a leaf.
    fn var_of(&self, value: Value) -> Option<u32> {
        self.vars
            .iter()
            .position(|&seen| seen == value)
            .map(|var| var as u32)
    }

    /// `implies_node` under a fixed variable: when a node tests `fixed`, only its high subtree
    /// remains (the invocation's bit is true). `None` leaves every variable free.
    fn implies_node(
        &self,
        fixed: Option<u32>,
        a: NodeId,
        b: NodeId,
        memo: &mut HashMap<(NodeId, NodeId), bool>,
    ) -> bool {
        if let Some(var) = fixed {
            if self.node_var(a) == Some(var) {
                return self.implies_node(fixed, self.nodes[a as usize].high, b, memo);
            }
            if self.node_var(b) == Some(var) {
                return self.implies_node(fixed, a, self.nodes[b as usize].high, memo);
            }
        }
        if a == 0 || b == 1 {
            return true;
        }
        if a == 1 || b == 0 {
            return false;
        }
        if let Some(&result) = memo.get(&(a, b)) {
            return result;
        }
        let left = self.nodes[a as usize];
        let right = self.nodes[b as usize];
        let result = if left.var == right.var {
            self.implies_node(fixed, left.low, right.low, memo)
                && self.implies_node(fixed, left.high, right.high, memo)
        } else if left.var < right.var {
            self.implies_node(fixed, left.low, b, memo)
                && self.implies_node(fixed, left.high, b, memo)
        } else {
            self.implies_node(fixed, a, right.low, memo)
                && self.implies_node(fixed, a, right.high, memo)
        };
        memo.insert((a, b), result);
        result
    }

    /// The variable a node tests, or `None` for a terminal.
    fn node_var(&self, node: NodeId) -> Option<u32> {
        (node > 1).then(|| self.nodes[node as usize].var)
    }

    fn apply(&mut self, op: Op, a: NodeId, b: NodeId) -> Result<NodeId, MaskCapExceeded> {
        match op {
            Op::And => {
                if a == 0 || b == 0 {
                    return Ok(0);
                }
                if a == 1 {
                    return Ok(b);
                }
                if b == 1 {
                    return Ok(a);
                }
                if a == b {
                    return Ok(a);
                }
            }
            Op::Or => {
                if a == 1 || b == 1 {
                    return Ok(1);
                }
                if a == 0 {
                    return Ok(b);
                }
                if b == 0 {
                    return Ok(a);
                }
                if a == b {
                    return Ok(a);
                }
            }
            Op::Xor => {
                if a == 0 {
                    return Ok(b);
                }
                if b == 0 {
                    return Ok(a);
                }
                if a == 1 {
                    return self.negate(b);
                }
                if b == 1 {
                    return self.negate(a);
                }
                if a == b {
                    return Ok(0);
                }
            }
        }
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        if let Some(&node) = self.apply_cache.get(&(op, a, b)) {
            return Ok(node);
        }
        let left = self.nodes[a as usize];
        let right = self.nodes[b as usize];
        let node = if left.var == right.var {
            let low = self.apply(op, left.low, right.low)?;
            let high = self.apply(op, left.high, right.high)?;
            self.mk(left.var, low, high)?
        } else if left.var < right.var {
            let low = self.apply(op, left.low, b)?;
            let high = self.apply(op, left.high, b)?;
            self.mk(left.var, low, high)?
        } else {
            let low = self.apply(op, a, right.low)?;
            let high = self.apply(op, a, right.high)?;
            self.mk(right.var, low, high)?
        };
        self.apply_cache.insert((op, a, b), node);
        Ok(node)
    }

    fn negate(&mut self, node: NodeId) -> Result<NodeId, MaskCapExceeded> {
        if node == 0 {
            return Ok(1);
        }
        if node == 1 {
            return Ok(0);
        }
        if let Some(&flipped) = self.not_cache.get(&node) {
            return Ok(flipped);
        }
        let entry = self.nodes[node as usize];
        let low = self.negate(entry.low)?;
        let high = self.negate(entry.high)?;
        let flipped = self.mk(entry.var, low, high)?;
        self.not_cache.insert(node, flipped);
        Ok(flipped)
    }

    fn mk(&mut self, var: u32, low: NodeId, high: NodeId) -> Result<NodeId, MaskCapExceeded> {
        if low == high {
            return Ok(low);
        }
        if let Some(&node) = self.unique.get(&(var, low, high)) {
            return Ok(node);
        }
        if self.nodes.len().saturating_sub(2) >= self.cap {
            return Err(MaskCapExceeded);
        }
        let node = self.nodes.len() as NodeId;
        self.nodes.push(Node { var, low, high });
        self.unique.insert((var, low, high), node);
        Ok(node)
    }
}

/// Every mask-valued SSA value of one function, with the width's pairing.
#[derive(Debug)]
pub(super) struct MaskMap {
    masks: HashMap<Value, MaskExpr>,
    /// Each wave64 mask dword's other half, both directions.
    pairs: HashMap<Value, Value>,
    /// Mask values whose incoming edges or halves do not agree: no single bit exists.
    split: HashSet<Value>,
    /// Values read as masks that are not masks, with the pc that broke the domain.
    invalid: HashMap<Value, usize>,
    /// Instructions whose mask use is invalid without a written value to charge.
    invalid_insts: HashSet<usize>,
    /// The SSA value of the entry EXEC input, when the function reads EXEC before writing it.
    entry_exec: Option<Value>,
    wave64: bool,
}

impl MaskMap {
    fn new(wave64: bool) -> Self {
        Self {
            masks: HashMap::new(),
            pairs: HashMap::new(),
            split: HashSet::new(),
            invalid: HashMap::new(),
            invalid_insts: HashSet::new(),
            entry_exec: None,
            wave64,
        }
    }

    /// The SSA value [`evaluate`] seeded as the entry-EXEC leaf, or `None` when the function
    /// writes EXEC before it ever reads it.
    pub(super) fn entry_exec(&self) -> Option<Value> {
        self.entry_exec
    }
}

/// The invocation's bit of a mask value. A wave64 value has one only when its halves agree.
pub(super) fn bit(map: &MaskMap, value: Value) -> Option<MaskExpr> {
    if map.split.contains(&value) || map.invalid.contains_key(&value) {
        return None;
    }
    let expr = *map.masks.get(&value)?;
    if map.wave64 {
        let partner = *map.pairs.get(&value)?;
        if map.split.contains(&partner) || map.masks.get(&partner).copied() != Some(expr) {
            return None;
        }
    }
    Some(expr)
}

/// The first instruction that breaks the mask domain, in program order, or `None` when every
/// mask read has one bit.
///
/// [`evaluate`] classifies; this is Q4's only refusal site. Refusing here rather than during
/// evaluation keeps Q1–Q3's earlier refusals first and makes Q4 load-bearing.
pub(super) fn first_invalid_read<'a>(
    map: &MaskMap,
    function: &'a ir::Function,
) -> Option<&'a ir::Inst> {
    for block in &function.blocks {
        for inst in &block.insts {
            if produced_invalid(map, inst) || reads_invalid_mask(map, inst) {
                return Some(inst);
            }
        }
    }
    None
}

/// Whether `inst` produced a value the evaluator marked invalid.
fn produced_invalid(map: &MaskMap, inst: &ir::Inst) -> bool {
    map.invalid_insts.contains(&inst.pc)
        || inst
            .writes
            .iter()
            .any(|&(_, value)| map.invalid.contains_key(&value))
}

/// Whether `inst` reads a mask where one bit is required and the value has none. Constants
/// `0`/all-ones are valid masks; any other constant is lane-indexed and invalid.
fn reads_invalid_mask(map: &MaskMap, inst: &ir::Inst) -> bool {
    if inst
        .exec_mask
        .iter()
        .any(|&(_, value)| bit(map, value).is_none())
    {
        return true;
    }
    let name = inst.name();
    if name.contains("saveexec") {
        let Some(operand) = inst.instr.fields.source("SSRC0") else {
            return true;
        };
        if !operand_has_bit(map, inst, operand) {
            return true;
        }
    }
    if is_mask_bitwise(map, inst) {
        let Ok(operands) = source_operands(inst) else {
            return true;
        };
        if operands
            .iter()
            .any(|&operand| !operand_has_bit(map, inst, operand))
        {
            return true;
        }
    }
    if matches!(name, "s_cbranch_execz" | "s_cbranch_execnz") {
        return inst
            .reads
            .iter()
            .any(|&(reg, value)| is_exec_code(reg) && bit(map, value).is_none());
    }
    false
}

fn operand_has_bit(map: &MaskMap, inst: &ir::Inst, operand: Operand) -> bool {
    match mask_register(operand) {
        Some(code) => inst
            .read(Reg::S(code))
            .is_some_and(|value| bit(map, value).is_some()),
        None => constant_bits(operand).is_some_and(|bits| bits == 0 || bits == u32::MAX),
    }
}

/// Whether a plain bitwise operation works on masks: a mask destination, a VCC/EXEC source
/// operand, or a source or written value the evaluator classified as a mask.
fn is_mask_bitwise(map: &MaskMap, inst: &ir::Inst) -> bool {
    let destination = scalar_writes(inst)
        .iter()
        .any(|&(code, _)| is_mask_code(code));
    let operand = source_operands(inst).is_ok_and(|operands| {
        operands
            .iter()
            .any(|&operand| mask_register(operand).is_some_and(is_mask_code))
    });
    let value = inst.reads.iter().chain(&inst.writes).any(|&(_, value)| {
        map.masks.contains_key(&value)
            || map.split.contains(&value)
            || map.invalid.contains_key(&value)
    });
    is_bitwise(inst.name()) && (destination || operand || value)
}

fn is_exec_code(reg: Reg) -> bool {
    matches!(reg, Reg::S(126) | Reg::S(127))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolved {
    Mask(MaskExpr),
    /// A mask value whose edges disagree, so it has no single bit.
    Split,
    /// Read as a mask, but not a mask domain value.
    Invalid,
    /// The value is defined, but not as a mask.
    NotMask,
    /// No reaching definition at all.
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Demand {
    Optional,
    Mask,
}

#[derive(Clone, Copy)]
enum Def<'a> {
    Inst(&'a ir::Inst),
    Phi(&'a ir::Phi, usize),
}

/// Maps every mask value of `function` to its canonical expression.
///
/// `masks` must be a fresh instance: the leaves it hands out are the expression's variables.
/// The caller owns the node budget ([`MASK_NODE_CAP`] by convention). Domain violations are
/// recorded in the map and exposed by [`first_invalid_read`]; only crossing the node cap is an
/// `Err`, charged to the instruction that crossed it.
pub(super) fn evaluate(function: &ir::Function, masks: &mut Masks) -> Result<MaskMap, ShaderError> {
    let mut eval = Evaluator::new(function, masks);
    eval.seed_entry_exec()?;
    eval.register_compare_leaves()?;

    let mut values: Vec<Value> = eval.defs.keys().copied().collect();
    values.sort_unstable();
    for value in values {
        eval.resolve(value, Demand::Optional)?;
    }
    Ok(eval.finish())
}

struct Evaluator<'a> {
    function: &'a ir::Function,
    masks: &'a mut Masks,
    /// The SSA value the entry EXEC was seeded from, when it is a function input.
    entry_exec: Option<Value>,
    defs: HashMap<Value, Def<'a>>,
    compare_leaves: HashMap<Value, MaskExpr>,
    resolved: HashMap<Value, Resolved>,
    active: HashSet<Value>,
    pairs: HashMap<Value, Value>,
    invalid: HashMap<Value, usize>,
    invalid_insts: HashSet<usize>,
}

impl<'a> Evaluator<'a> {
    fn new(function: &'a ir::Function, masks: &'a mut Masks) -> Self {
        let mut defs = HashMap::new();
        for (block_index, block) in function.blocks.iter().enumerate() {
            for inst in &block.insts {
                for &(_, value) in &inst.writes {
                    defs.insert(value, Def::Inst(inst));
                }
            }
            for phi in &block.phis {
                defs.insert(phi.value, Def::Phi(phi, block_index));
            }
        }
        Self {
            function,
            masks,
            entry_exec: None,
            defs,
            compare_leaves: HashMap::new(),
            resolved: HashMap::new(),
            active: HashSet::new(),
            pairs: HashMap::new(),
            invalid: HashMap::new(),
            invalid_insts: HashSet::new(),
        }
    }

    fn seed_entry_exec(&mut self) -> Result<(), ShaderError> {
        let low = self
            .function
            .inputs
            .iter()
            .find(|(reg, _)| *reg == Reg::S(126))
            .map(|&(_, value)| value);
        let Some(low) = low else {
            return Ok(());
        };
        let leaf = self.masks.leaf(low).map_err(|_| self.cap_error(None))?;
        self.resolved.insert(low, Resolved::Mask(leaf));
        self.entry_exec = Some(low);
        if self.function.wave64 {
            let high = self
                .function
                .inputs
                .iter()
                .find(|(reg, _)| *reg == Reg::S(127))
                .map(|&(_, value)| value);
            if let Some(high) = high {
                self.resolved.insert(high, Resolved::Mask(leaf));
                self.pair(low, high);
            }
        }
        Ok(())
    }

    fn register_compare_leaves(&mut self) -> Result<(), ShaderError> {
        let mut compares: Vec<(&ir::Inst, Value)> = Vec::new();
        for block in &self.function.blocks {
            for inst in &block.insts {
                if is_compare(inst)
                    && let Some((_, value)) = scalar_writes(inst).first()
                {
                    compares.push((inst, *value));
                }
            }
        }
        compares.sort_by_key(|&(_, value)| value);
        for (inst, value) in compares {
            let leaf = self.masks.leaf(value).map_err(|_| unsupported(inst))?;
            self.compare_leaves.insert(value, leaf);
        }
        Ok(())
    }

    fn resolve(&mut self, value: Value, demand: Demand) -> Result<Resolved, ShaderError> {
        if value == Value(u32::MAX) {
            return Ok(Resolved::Missing);
        }
        if let Some(&cached) = self.resolved.get(&value)
            && !(cached == Resolved::NotMask && demand == Demand::Mask)
        {
            return Ok(cached);
        }
        if !self.active.insert(value) {
            // An `Optional` probe that re-enters a value is chasing a loop-carried phi and has
            // not found a mask there. A mask demand meets a mask cycle: mark it invalid so Q4
            // refuses at the read that demanded it.
            if demand == Demand::Optional {
                return Ok(Resolved::NotMask);
            }
            self.invalid_def(value);
            return Ok(Resolved::Invalid);
        }
        let result = match self.defs.get(&value).copied() {
            Some(Def::Inst(inst)) => self.resolve_inst(inst, value, demand),
            Some(Def::Phi(phi, block)) => self.resolve_phi(phi, block, value, demand),
            None => Ok(Resolved::Missing),
        };
        self.active.remove(&value);
        let result = result?;
        if result != Resolved::NotMask {
            self.resolved.insert(value, result);
        }
        Ok(result)
    }

    fn resolve_inst(
        &mut self,
        inst: &ir::Inst,
        value: Value,
        demand: Demand,
    ) -> Result<Resolved, ShaderError> {
        let name = inst.name();
        if is_compare(inst) {
            self.compare(inst)?;
        } else if name.contains("saveexec") {
            self.saveexec(inst)?;
        } else if is_bitwise(name) {
            self.bitwise(inst, demand)?;
        } else {
            return Ok(Resolved::NotMask);
        }
        Ok(self
            .resolved
            .get(&value)
            .copied()
            .unwrap_or(Resolved::NotMask))
    }

    fn compare(&mut self, inst: &ir::Inst) -> Result<(), ShaderError> {
        let Some(old) = self.exec_guard(inst)? else {
            self.reject(inst);
            return Ok(());
        };
        let Some((_, first)) = scalar_writes(inst).first().copied() else {
            self.reject(inst);
            return Ok(());
        };
        let leaf = match self.compare_leaves.get(&first) {
            Some(&leaf) => leaf,
            None => {
                let leaf = self
                    .masks
                    .leaf(first)
                    .map_err(|_| self.cap_error(Some(inst)))?;
                self.compare_leaves.insert(first, leaf);
                leaf
            }
        };
        let expr = self
            .masks
            .and(old, leaf)
            .map_err(|_| self.cap_error(Some(inst)))?;
        let writes = scalar_writes(inst);
        for &(_, value) in &writes {
            self.resolved.insert(value, Resolved::Mask(expr));
        }
        if self.function.wave64 && writes.len() >= 2 {
            self.pair(writes[0].1, writes[1].1);
        }
        Ok(())
    }

    fn saveexec(&mut self, inst: &ir::Inst) -> Result<(), ShaderError> {
        let name = inst.name();
        let wide = name.ends_with("_b64");
        if wide != self.function.wave64 {
            self.reject(inst);
            return Ok(());
        }
        let Some(old) = self.exec_guard(inst)? else {
            self.reject(inst);
            return Ok(());
        };
        let Some(Operand::Sgpr(dst)) = inst.instr.fields.scalar("SDST") else {
            self.reject(inst);
            return Ok(());
        };
        if wide && (dst % 2 != 0 || dst >= 126) {
            self.reject(inst);
            return Ok(());
        }
        let Some(source) = inst.instr.fields.source("SSRC0") else {
            self.reject(inst);
            return Ok(());
        };
        let Some(src) = self.source_mask(inst, source, wide)? else {
            self.reject(inst);
            return Ok(());
        };
        let Some(op) = name
            .strip_prefix("s_")
            .and_then(|rest| rest.split("_saveexec").next())
        else {
            self.reject(inst);
            return Ok(());
        };
        let result = self
            .apply_stem(op, &[src, old])
            .map_err(|_| self.cap_error(Some(inst)))?;

        if !matches!(dst, 126 | 127) {
            let Some(saved) = self.write_values(inst, dst, if wide { 2 } else { 1 }) else {
                self.reject(inst);
                return Ok(());
            };
            for &value in &saved {
                self.resolved.insert(value, Resolved::Mask(old));
            }
            if self.function.wave64 && wide {
                self.pair(saved[0], saved[1]);
            }
        }

        let Some(low) = self.last_write(inst, 126) else {
            self.reject(inst);
            return Ok(());
        };
        self.resolved.insert(low, Resolved::Mask(result));
        if self.function.wave64 {
            let Some(high) = self.last_write(inst, 127) else {
                self.reject(inst);
                return Ok(());
            };
            self.resolved.insert(high, Resolved::Mask(result));
            self.pair(low, high);
        }
        Ok(())
    }

    fn bitwise(&mut self, inst: &ir::Inst, demand: Demand) -> Result<(), ShaderError> {
        let name = inst.name();
        let wide = name.ends_with("_b64");
        let Ok(operands) = source_operands(inst) else {
            self.reject(inst);
            return Ok(());
        };
        let dest_is_mask = scalar_writes(inst)
            .iter()
            .any(|&(code, _)| is_mask_code(code));
        let mut any_source_mask = false;
        if !dest_is_mask {
            for &operand in &operands {
                if let Some(code) = mask_register(operand)
                    && self.source_has_mask(inst, code, wide)?
                {
                    any_source_mask = true;
                    break;
                }
            }
        }
        if !dest_is_mask && !any_source_mask {
            // An ordinary scalar op is not a mask just because its sources are constants: the
            // `0`/all-ones row holds only for a constant used as a mask. At `Optional` the value
            // stays not-a-mask, so a later data read is not a whole-wave observation; a later
            // mask demand resolves it again, because `NotMask` is not cached.
            if demand != Demand::Mask {
                return Ok(());
            }
            let constant_mask = all_sources_constant_mask(&operands);
            // A single `_b32` constant is not a wave64 mask: two dwords make the pair, so the
            // eager classification only covers whole-width constants. A later mask context
            // still demands it and marks the half-width form invalid.
            let evaluable = constant_mask && (!self.function.wave64 || wide);
            if !evaluable {
                self.reject(inst);
                return Ok(());
            }
        }
        if wide != self.function.wave64 {
            // A mask-touching `_b64` form is a wave64 pair and a mask-touching `_b32` form a
            // wave32 mask; a mismatch has no single bit, so it is invalid rather than a pair.
            self.reject(inst);
            return Ok(());
        }
        let mut exprs = Vec::with_capacity(operands.len());
        for &operand in &operands {
            let Some(expr) = self.source_mask(inst, operand, wide)? else {
                self.reject(inst);
                return Ok(());
            };
            exprs.push(expr);
        }
        let Some(stem) = scalar_stem(name) else {
            self.reject(inst);
            return Ok(());
        };
        let result = self
            .apply_stem(stem, &exprs)
            .map_err(|_| self.cap_error(Some(inst)))?;
        let writes = scalar_writes(inst);
        if writes.is_empty() && (dest_is_mask || any_source_mask || demand == Demand::Mask) {
            self.reject(inst);
            return Ok(());
        }
        for &(_, value) in &writes {
            self.resolved.insert(value, Resolved::Mask(result));
        }
        if self.function.wave64 && wide && writes.len() >= 2 {
            self.pair(writes[0].1, writes[1].1);
        }
        Ok(())
    }

    fn resolve_phi(
        &mut self,
        phi: &ir::Phi,
        block: usize,
        value: Value,
        demand: Demand,
    ) -> Result<Resolved, ShaderError> {
        if self.function.wave64
            && let Some(partner) = Self::partner_phi(self.function, phi, block)
        {
            return self.resolve_phi_pair(phi, partner, value, demand);
        }
        let mut results = Vec::with_capacity(phi.args.len());
        for &arg in &phi.args {
            results.push(self.resolve(arg, demand)?);
        }
        let result = combine_phi_results(&results, demand);
        self.remember_phi(phi.value, result);
        Ok(result)
    }

    fn resolve_phi_pair(
        &mut self,
        phi: &ir::Phi,
        partner: &ir::Phi,
        value: Value,
        demand: Demand,
    ) -> Result<Resolved, ShaderError> {
        let (low, high) = match (phi.reg, partner.reg) {
            (Reg::S(code), _) if code % 2 == 0 => (phi, partner),
            _ => (partner, phi),
        };
        let mut low_args = self.phi_args(low, Demand::Optional)?;
        let mut high_args = self.phi_args(high, Demand::Optional)?;
        let any_mask = |args: &[Resolved]| {
            args.iter().any(|result| {
                matches!(
                    result,
                    Resolved::Mask(_) | Resolved::Split | Resolved::Invalid
                )
            })
        };
        if demand == Demand::Optional && !any_mask(&low_args) && !any_mask(&high_args) {
            self.remember_phi(low.value, Resolved::NotMask);
            self.remember_phi(high.value, Resolved::NotMask);
            return Ok(Resolved::NotMask);
        }
        if demand == Demand::Mask || any_mask(&low_args) || any_mask(&high_args) {
            low_args = self.phi_args(low, Demand::Mask)?;
            high_args = self.phi_args(high, Demand::Mask)?;
        }
        let low_result = combine_phi_results(&low_args, Demand::Mask);
        let high_result = combine_phi_results(&high_args, Demand::Mask);
        let mut paired = matches!(
            (low_result, high_result),
            (Resolved::Mask(_), Resolved::Mask(_))
        ) && low.args.len() == high.args.len();
        if paired {
            for (&low_arg, &high_arg) in low.args.iter().zip(&high.args) {
                let left = self.resolve(low_arg, Demand::Mask)?;
                let right = self.resolve(high_arg, Demand::Mask)?;
                match (left, right) {
                    (Resolved::Mask(a), Resolved::Mask(b)) if a == b => {}
                    _ => {
                        paired = false;
                        break;
                    }
                }
            }
        }
        let (low_result, high_result) = if !paired {
            (Resolved::Split, Resolved::Split)
        } else {
            match (low_result, high_result) {
                (Resolved::Mask(a), Resolved::Mask(b)) if a == b => {
                    (Resolved::Mask(a), Resolved::Mask(a))
                }
                _ => (Resolved::Split, Resolved::Split),
            }
        };
        self.remember_phi(low.value, low_result);
        self.remember_phi(high.value, high_result);
        if matches!(
            (low_result, high_result),
            (Resolved::Mask(_), Resolved::Mask(_))
        ) {
            self.pair(low.value, high.value);
        }
        Ok(self
            .resolved
            .get(&value)
            .copied()
            .unwrap_or(Resolved::NotMask))
    }

    fn phi_args(&mut self, phi: &ir::Phi, demand: Demand) -> Result<Vec<Resolved>, ShaderError> {
        let mut results = Vec::with_capacity(phi.args.len());
        for &arg in &phi.args {
            results.push(self.resolve(arg, demand)?);
        }
        Ok(results)
    }

    fn remember_phi(&mut self, value: Value, result: Resolved) {
        match result {
            Resolved::Mask(_) | Resolved::Split | Resolved::Invalid | Resolved::Missing => {
                self.resolved.insert(value, result);
            }
            Resolved::NotMask => {
                self.resolved.remove(&value);
            }
        }
    }

    fn partner_phi(function: &'a ir::Function, phi: &ir::Phi, block: usize) -> Option<&'a ir::Phi> {
        let Reg::S(code) = phi.reg else {
            return None;
        };
        let partner = Reg::S(code ^ 1);
        function
            .blocks
            .get(block)?
            .phis
            .iter()
            .find(|other| other.reg == partner)
    }

    fn exec_guard(&mut self, inst: &ir::Inst) -> Result<Option<MaskExpr>, ShaderError> {
        let Some(low) = inst.read(Reg::S(126)) else {
            return Ok(None);
        };
        let Some(low) = self.expect_mask(low, inst)? else {
            return Ok(None);
        };
        if self.function.wave64 {
            let Some(high) = inst.read(Reg::S(127)) else {
                return Ok(None);
            };
            let Some(high) = self.expect_mask(high, inst)? else {
                return Ok(None);
            };
            if low != high {
                return Ok(None);
            }
        }
        Ok(Some(low))
    }

    /// `Some` when `value` is a mask; otherwise the value is recorded invalid and the caller
    /// rejects the reading instruction.
    fn expect_mask(
        &mut self,
        value: Value,
        inst: &ir::Inst,
    ) -> Result<Option<MaskExpr>, ShaderError> {
        match self.resolve(value, Demand::Mask)? {
            Resolved::Mask(expr) => Ok(Some(expr)),
            _ => {
                self.mark_invalid(value, inst.pc);
                Ok(None)
            }
        }
    }

    fn source_mask(
        &mut self,
        inst: &ir::Inst,
        operand: Operand,
        wide: bool,
    ) -> Result<Option<MaskExpr>, ShaderError> {
        if let Some(code) = mask_register(operand) {
            let pair = wide && self.function.wave64;
            if wide && code % 2 != 0 {
                return Ok(None);
            }
            let Some(low) = inst.read(Reg::S(code)) else {
                return Ok(None);
            };
            let Some(low) = self.expect_mask(low, inst)? else {
                return Ok(None);
            };
            if pair {
                let Some(high) = inst.read(Reg::S(code + 1)) else {
                    return Ok(None);
                };
                let Some(high) = self.expect_mask(high, inst)? else {
                    return Ok(None);
                };
                if low != high {
                    return Ok(None);
                }
            }
            Ok(Some(low))
        } else {
            self.constant_mask(inst, operand)
        }
    }

    fn source_has_mask(
        &mut self,
        inst: &ir::Inst,
        code: u8,
        wide: bool,
    ) -> Result<bool, ShaderError> {
        let count = if wide && self.function.wave64 { 2 } else { 1 };
        for offset in 0..count {
            let Some(value) = inst.read(Reg::S(code + offset)) else {
                continue;
            };
            // A value still being resolved is a loop-carried phi on an `Optional` probe: it is
            // a mask only if something actually demands one, and that demand resolves it again.
            if self.active.contains(&value) {
                continue;
            }
            if matches!(
                self.resolve(value, Demand::Optional)?,
                Resolved::Mask(_) | Resolved::Split | Resolved::Invalid
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn constant_mask(
        &mut self,
        inst: &ir::Inst,
        operand: Operand,
    ) -> Result<Option<MaskExpr>, ShaderError> {
        let Some(bits) = constant_bits(operand) else {
            return Ok(None);
        };
        match bits {
            0 => self
                .masks
                .fals()
                .map(Some)
                .map_err(|_| self.cap_error(Some(inst))),
            u32::MAX => self
                .masks
                .tru()
                .map(Some)
                .map_err(|_| self.cap_error(Some(inst))),
            _ => Ok(None),
        }
    }

    fn apply_stem(&mut self, stem: &str, exprs: &[MaskExpr]) -> Result<MaskExpr, MaskCapExceeded> {
        let (&a, rest) = exprs.split_first().ok_or(MaskCapExceeded)?;
        match stem {
            "mov" => Ok(a),
            "not" => self.masks.not(a),
            "and" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                self.masks.and(a, b)
            }
            "or" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                self.masks.or(a, b)
            }
            "xor" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                self.masks.xor(a, b)
            }
            "andn1" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                let not_a = self.masks.not(a)?;
                self.masks.and(not_a, b)
            }
            "andn2" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                let not_b = self.masks.not(b)?;
                self.masks.and(a, not_b)
            }
            "orn1" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                let not_a = self.masks.not(a)?;
                self.masks.or(not_a, b)
            }
            "orn2" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                let not_b = self.masks.not(b)?;
                self.masks.or(a, not_b)
            }
            "nand" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                let both = self.masks.and(a, b)?;
                self.masks.not(both)
            }
            "nor" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                let either = self.masks.or(a, b)?;
                self.masks.not(either)
            }
            "xnor" => {
                let &b = rest.first().ok_or(MaskCapExceeded)?;
                let either = self.masks.xor(a, b)?;
                self.masks.not(either)
            }
            _ => Err(MaskCapExceeded),
        }
    }

    fn write_values(&self, inst: &ir::Inst, first: u8, count: u8) -> Option<Vec<Value>> {
        (0..count)
            .map(|offset| self.last_write(inst, first + offset))
            .collect()
    }

    fn last_write(&self, inst: &ir::Inst, code: u8) -> Option<Value> {
        inst.writes
            .iter()
            .rev()
            .find_map(|&(reg, value)| match reg {
                Reg::S(register) if register == code => Some(value),
                _ => None,
            })
    }

    fn pair(&mut self, a: Value, b: Value) {
        if a != b {
            self.pairs.insert(a, b);
            self.pairs.insert(b, a);
        }
    }

    /// Records that `value` was read as a mask but is not one, charged to `pc`.
    fn mark_invalid(&mut self, value: Value, pc: usize) {
        self.invalid.entry(value).or_insert(pc);
        self.resolved.insert(value, Resolved::Invalid);
    }

    /// Records the cycle the evaluator ran into at the value's own definition.
    fn invalid_def(&mut self, value: Value) {
        let pc = match self.defs.get(&value).copied() {
            Some(Def::Inst(inst)) => inst.pc,
            Some(Def::Phi(_, block)) => self
                .function
                .blocks
                .get(block)
                .and_then(|block| block.insts.last())
                .map_or(0, |inst| inst.pc),
            None => 0,
        };
        self.mark_invalid(value, pc);
    }

    /// Records a domain violation at `inst`, charging every value it writes so that
    /// [`first_invalid_read`] finds it as the producer.
    fn reject(&mut self, inst: &ir::Inst) {
        if inst.writes.is_empty() {
            self.invalid_insts.insert(inst.pc);
            return;
        }
        for &(_, value) in &inst.writes {
            self.mark_invalid(value, inst.pc);
        }
    }

    fn finish(self) -> MaskMap {
        let mut map = MaskMap::new(self.function.wave64);
        for (value, result) in self.resolved {
            match result {
                Resolved::Mask(expr) => {
                    map.masks.insert(value, expr);
                }
                Resolved::Split => {
                    map.split.insert(value);
                }
                Resolved::Invalid | Resolved::NotMask | Resolved::Missing => {}
            }
        }
        map.pairs = self.pairs;
        map.invalid = self.invalid;
        map.invalid_insts = self.invalid_insts;
        map.entry_exec = self.entry_exec;
        map
    }

    fn cap_error(&self, inst: Option<&ir::Inst>) -> ShaderError {
        let first = self
            .function
            .blocks
            .iter()
            .flat_map(|block| &block.insts)
            .next();
        match inst.or(first) {
            Some(inst) => unsupported(inst),
            None => ShaderError::Malformed {
                pc: 0,
                what: "a mask node cap with no instruction to charge",
            },
        }
    }
}

fn combine_phi_results(results: &[Resolved], demand: Demand) -> Resolved {
    if results.is_empty() {
        return Resolved::NotMask;
    }
    let mut any_mask = false;
    let mut any_split = false;
    let mut any_invalid = false;
    let mut any_non_mask = false;
    let mut any_missing = false;
    let mut first = None;
    let mut differ = false;
    for &result in results {
        match result {
            Resolved::Mask(expr) => {
                any_mask = true;
                match first {
                    None => first = Some(expr),
                    Some(seen) if seen != expr => differ = true,
                    _ => {}
                }
            }
            Resolved::Split => any_split = true,
            Resolved::Invalid => any_invalid = true,
            Resolved::NotMask => any_non_mask = true,
            Resolved::Missing => any_missing = true,
        }
    }
    if !any_mask && !any_split && !any_invalid {
        if demand == Demand::Mask && any_missing {
            return Resolved::Missing;
        }
        return Resolved::NotMask;
    }
    if any_missing {
        return Resolved::Missing;
    }
    if any_invalid {
        return Resolved::Invalid;
    }
    if any_non_mask || any_split || differ {
        return Resolved::Split;
    }
    match first {
        Some(expr) => Resolved::Mask(expr),
        None => Resolved::Split,
    }
}

fn is_compare(inst: &ir::Inst) -> bool {
    inst.name().starts_with("v_cmp")
}

fn scalar_stem(name: &str) -> Option<&str> {
    let stem = name.strip_prefix("s_")?;
    let stem = stem
        .strip_suffix("_b32")
        .or_else(|| stem.strip_suffix("_b64"))?;
    if stem.contains('_') {
        return None;
    }
    Some(stem)
}

fn is_bitwise(name: &str) -> bool {
    scalar_stem(name).is_some_and(|stem| {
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
    })
}

fn is_mask_code(code: u8) -> bool {
    matches!(code, 106 | 107 | 126 | 127)
}

fn scalar_writes(inst: &ir::Inst) -> Vec<(u8, Value)> {
    inst.writes
        .iter()
        .filter_map(|&(reg, value)| match reg {
            Reg::S(code) => Some((code, value)),
            Reg::Scc | Reg::V(_) => None,
        })
        .collect()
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

fn mask_register(operand: Operand) -> Option<u8> {
    match operand {
        Operand::Sgpr(code) => Some(code),
        Operand::Exec => Some(126),
        Operand::ExecHi => Some(127),
        Operand::Vcc => Some(106),
        Operand::VccHi => Some(107),
        _ => None,
    }
}

fn constant_bits(operand: Operand) -> Option<u32> {
    match operand {
        Operand::Inline(value) => Some(value as u32),
        Operand::InlineF32(value) => Some(value.to_bits()),
        Operand::Literal(value) => Some(value),
        Operand::Null => Some(0),
        _ => None,
    }
}

fn all_sources_constant_mask(operands: &[Operand]) -> bool {
    !operands.is_empty()
        && operands.iter().all(|&operand| {
            constant_bits(operand).is_some_and(|bits| bits == 0 || bits == u32::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::generated::{Encoding, Opcode};
    use crate::ir::{self, Reg, Value};
    use crate::isa::Instr;
    use crate::lower::ComputeInterface;
    use crate::lower::test_support::{function, iface, mov_s, sop2, with};

    fn function_of(instrs: &[Instr], wave64: bool) -> ir::Function {
        let iface = ComputeInterface { wave64, ..iface() };
        function(instrs, &iface)
    }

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

    fn opcode_of(mnemonic: &str) -> Opcode {
        *Opcode::ALL
            .iter()
            .find(|opcode| opcode.mnemonic() == mnemonic)
            .unwrap_or_else(|| panic!("no opcode named {mnemonic}"))
    }

    fn saveexec(op: &str, wide: bool, dst: u8, src: u32) -> Instr {
        let suffix = if wide { "b64" } else { "b32" };
        with(
            opcode_of(&format!("s_{op}_saveexec_{suffix}")),
            &[("SDST", u32::from(dst)), ("SSRC0", src)],
        )
    }

    fn input(function: &ir::Function, code: u8) -> Value {
        function
            .inputs
            .iter()
            .find(|(reg, _)| *reg == Reg::S(code))
            .map(|&(_, value)| value)
            .unwrap_or_else(|| panic!("s{code} is an entry input"))
    }

    fn write(function: &ir::Function, block: usize, index: usize, code: u8) -> Value {
        function.blocks[block].insts[index]
            .write(Reg::S(code))
            .unwrap_or_else(|| panic!("s{code} is written"))
    }

    /// Evaluates a BDD at the two leaves under test, in creation order.
    fn eval(masks: &Masks, expr: MaskExpr, a: bool, b: bool) -> bool {
        let mut node = expr.0;
        while node > 1 {
            let entry = masks.nodes[node as usize];
            node = match entry.var {
                0 => {
                    if a {
                        entry.high
                    } else {
                        entry.low
                    }
                }
                1 => {
                    if b {
                        entry.high
                    } else {
                        entry.low
                    }
                }
                var => panic!("a leaf beyond the two under test: variable {var}"),
            };
        }
        node == 1
    }

    #[test]
    fn absorption_restores_the_entry_mask() {
        let mut masks = Masks::new(MASK_NODE_CAP);
        let exec = masks.leaf(Value(1)).unwrap();
        let compare = masks.leaf(Value(2)).unwrap();
        let narrowed = masks.and(exec, compare).unwrap();
        assert_eq!(masks.or(narrowed, exec).unwrap(), exec, "(e & c) | e is e");
    }

    #[test]
    fn xor_else_mask_is_entry_and_not_compare() {
        let mut masks = Masks::new(MASK_NODE_CAP);
        let exec = masks.leaf(Value(1)).unwrap();
        let compare = masks.leaf(Value(2)).unwrap();
        let narrowed = masks.and(exec, compare).unwrap();
        let else_mask = masks.xor(exec, narrowed).unwrap();
        let not_compare = masks.not(compare).unwrap();
        let expected = masks.and(exec, not_compare).unwrap();
        assert_eq!(else_mask, expected, "e ^ (e & c) is e & ~c");
    }

    #[test]
    fn each_operation_agrees_with_a_truth_table_over_two_leaves() {
        let mut masks = Masks::new(MASK_NODE_CAP);
        let a = masks.leaf(Value(1)).unwrap();
        let b = masks.leaf(Value(2)).unwrap();
        let not_a = masks.not(a).unwrap();
        let and = masks.and(a, b).unwrap();
        let or = masks.or(a, b).unwrap();
        let xor = masks.xor(a, b).unwrap();
        for x in [false, true] {
            for y in [false, true] {
                assert_eq!(eval(&masks, and, x, y), x && y, "and at {x},{y}");
                assert_eq!(eval(&masks, or, x, y), x || y, "or at {x},{y}");
                assert_eq!(eval(&masks, xor, x, y), x ^ y, "xor at {x},{y}");
                assert_eq!(eval(&masks, not_a, x, y), !x, "not at {x},{y}");
            }
        }
        let fals = masks.fals().unwrap();
        let tru = masks.tru().unwrap();
        assert_eq!(masks.and(a, fals).unwrap(), fals);
        assert_eq!(masks.or(a, tru).unwrap(), tru);
        assert_eq!(masks.and(a, tru).unwrap(), a);
        assert_eq!(masks.or(a, fals).unwrap(), a);
    }

    #[test]
    fn implies_is_boolean_implication() {
        let mut masks = Masks::new(MASK_NODE_CAP);
        let exec = masks.leaf(Value(1)).unwrap();
        let compare = masks.leaf(Value(2)).unwrap();
        let narrowed = masks.and(exec, compare).unwrap();
        assert!(masks.implies(narrowed, exec), "(e & c) implies e");
        assert!(!masks.implies(exec, narrowed), "e does not imply (e & c)");
    }

    #[test]
    fn the_entry_exec_is_recorded_only_when_exec_is_read_first() {
        let instrs = vec![
            mov_s(126, 193),
            vopc_compare(Opcode::VCmpxEqU32, 128, 1),
            end(),
        ];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("the fixture classifies");
        assert_eq!(
            map.entry_exec(),
            None,
            "EXEC is written before it is ever read"
        );
        assert_eq!(
            masks.var_of(write(&function, 0, 1, 126)),
            Some(0),
            "the first leaf is the compare, not an entry EXEC"
        );

        let instrs = vec![vopc_compare(Opcode::VCmpxEqU32, 128, 1), end()];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("the fixture classifies");
        assert_eq!(map.entry_exec(), Some(input(&function, 126)));
        assert_eq!(
            masks.var_of(input(&function, 126)),
            Some(0),
            "the entry EXEC is the first leaf"
        );
    }

    #[test]
    fn implies_live_cofactors_only_the_seeded_entry_exec() {
        let mut masks = Masks::new(MASK_NODE_CAP);
        let entry = masks.leaf(Value(7)).unwrap();
        let tru = masks.tru().unwrap();
        assert!(
            masks.implies_live(Some(Value(7)), tru, entry),
            "the invocation's entry EXEC bit is true"
        );
        assert!(
            !masks.implies_live(None, tru, entry),
            "without a recorded entry value nothing is fixed"
        );

        let mut masks = Masks::new(MASK_NODE_CAP);
        let compare = masks.leaf(Value(7)).unwrap();
        let tru = masks.tru().unwrap();
        assert!(
            !masks.implies_live(None, tru, compare),
            "a compare in variable 0 is not the entry EXEC"
        );
        assert!(
            !masks.implies_live(Some(Value(99)), tru, compare),
            "a value outside the BDD fixes nothing"
        );
    }

    fn xor_chain(masks: &mut Masks, leaves: usize) -> Result<MaskExpr, MaskCapExceeded> {
        let mut expr = masks.tru()?;
        for index in 0..leaves {
            let leaf = masks.leaf(Value(index as u32))?;
            expr = masks.xor(expr, leaf)?;
        }
        Ok(expr)
    }

    #[test]
    fn the_node_cap_is_reported() {
        assert_eq!(
            xor_chain(&mut Masks::new(8), 8),
            Err(MaskCapExceeded),
            "a chain of eight leaves does not fit in eight nodes"
        );
        assert!(
            xor_chain(&mut Masks::new(MASK_NODE_CAP), 8).is_ok(),
            "the production cap holds the same chain"
        );
    }

    /// The ISA's own truth table for the ten saveexec operations.
    fn isa_saveexec(op: &str, src: bool, old: bool) -> bool {
        match op {
            "and" => src & old,
            "or" => src | old,
            "xor" => src ^ old,
            "andn1" => !src & old,
            "andn2" => src & !old,
            "orn1" => !src | old,
            "orn2" => src | !old,
            "nand" => !(src & old),
            "nor" => !(src | old),
            "xnor" => !(src ^ old),
            other => panic!("no saveexec op {other}"),
        }
    }

    type BinaryOp = fn(&mut Masks, MaskExpr, MaskExpr) -> Result<MaskExpr, MaskCapExceeded>;

    #[test]
    fn every_saveexec_op_narrows_exec_from_the_source_and_the_old_mask() {
        let ops: [(&str, BinaryOp); 10] = [
            ("and", |masks, a, b| masks.and(a, b)),
            ("or", |masks, a, b| masks.or(a, b)),
            ("xor", |masks, a, b| masks.xor(a, b)),
            ("andn1", |masks, a, b| {
                let not_a = masks.not(a)?;
                masks.and(not_a, b)
            }),
            ("andn2", |masks, a, b| {
                let not_b = masks.not(b)?;
                masks.and(a, not_b)
            }),
            ("orn1", |masks, a, b| {
                let not_a = masks.not(a)?;
                masks.or(not_a, b)
            }),
            ("orn2", |masks, a, b| {
                let not_b = masks.not(b)?;
                masks.or(a, not_b)
            }),
            ("nand", |masks, a, b| {
                let both = masks.and(a, b)?;
                masks.not(both)
            }),
            ("nor", |masks, a, b| {
                let either = masks.or(a, b)?;
                masks.not(either)
            }),
            ("xnor", |masks, a, b| {
                let either = masks.xor(a, b)?;
                masks.not(either)
            }),
        ];
        for (op, build) in ops {
            for wide in [false, true] {
                let instrs = vec![
                    vopc_compare(Opcode::VCmpEqU32, 128, 1),
                    saveexec(op, wide, 8, 106),
                    end(),
                ];
                let function = function_of(&instrs, wide);
                let mut masks = Masks::new(MASK_NODE_CAP);
                let map = evaluate(&function, &mut masks)
                    .unwrap_or_else(|error| panic!("s_{op}_saveexec at wave64={wide}: {error}"));
                let exec = masks.leaf(input(&function, 126)).unwrap();
                let compare = masks.leaf(write(&function, 0, 0, 106)).unwrap();
                let src = masks.and(exec, compare).unwrap();
                let expected = build(&mut masks, src, exec).unwrap();

                let exec_out = write(&function, 0, 1, 126);
                let actual = bit(&map, exec_out)
                    .unwrap_or_else(|| panic!("s_{op}_saveexec wave64={wide}: EXEC has no bit"));
                assert_eq!(
                    actual, expected,
                    "s_{op}_saveexec wave64={wide}: EXEC = op(src, old)"
                );
                let saved = write(&function, 0, 1, 8);
                let saved_bit = bit(&map, saved)
                    .unwrap_or_else(|| panic!("s_{op}_saveexec wave64={wide}: s8 has no bit"));
                assert_eq!(
                    saved_bit, exec,
                    "s_{op}_saveexec wave64={wide}: sD = old exec"
                );

                for entry in [false, true] {
                    for compare_bit in [false, true] {
                        let src_bit = entry && compare_bit;
                        assert_eq!(
                            eval(&masks, actual, entry, compare_bit),
                            isa_saveexec(op, src_bit, entry),
                            "s_{op}_saveexec wave64={wide}: ISA truth table"
                        );
                        assert_eq!(
                            eval(&masks, saved_bit, entry, compare_bit),
                            entry,
                            "s_{op}_saveexec wave64={wide}: sD truth table"
                        );
                    }
                }

                if wide {
                    assert_eq!(
                        bit(&map, write(&function, 0, 1, 127)),
                        Some(actual),
                        "s_{op}_saveexec: the EXEC halves agree"
                    );
                    assert_eq!(
                        bit(&map, write(&function, 0, 1, 9)),
                        Some(saved_bit),
                        "s_{op}_saveexec: the sD halves agree"
                    );
                }
            }
        }
    }

    #[test]
    fn v_cmp_intersects_exec_and_v_cmpx_writes_it() {
        for wide in [false, true] {
            let instrs = vec![vopc_compare(Opcode::VCmpEqU32, 128, 1), end()];
            let function = function_of(&instrs, wide);
            let mut masks = Masks::new(MASK_NODE_CAP);
            let map = evaluate(&function, &mut masks).unwrap();
            let exec = masks.leaf(input(&function, 126)).unwrap();
            let compare = masks.leaf(write(&function, 0, 0, 106)).unwrap();
            let expected = masks.and(exec, compare).unwrap();
            assert_eq!(
                bit(&map, write(&function, 0, 0, 106)),
                Some(expected),
                "v_cmp writes exec & cmp at wave64={wide}"
            );
            if wide {
                assert_eq!(
                    bit(&map, write(&function, 0, 0, 107)),
                    Some(expected),
                    "the VCC halves agree"
                );
            }

            let instrs = vec![vopc_compare(Opcode::VCmpxEqU32, 128, 1), end()];
            let function = function_of(&instrs, wide);
            let mut masks = Masks::new(MASK_NODE_CAP);
            let map = evaluate(&function, &mut masks).unwrap();
            let exec = masks.leaf(input(&function, 126)).unwrap();
            let compare = masks.leaf(write(&function, 0, 0, 126)).unwrap();
            let expected = masks.and(exec, compare).unwrap();
            assert_eq!(
                bit(&map, write(&function, 0, 0, 126)),
                Some(expected),
                "v_cmpx sets EXEC to exec & cmp at wave64={wide}"
            );
            if wide {
                assert_eq!(
                    bit(&map, write(&function, 0, 0, 127)),
                    Some(expected),
                    "the EXEC halves agree"
                );
            }
        }
    }

    #[test]
    fn a_non_zero_or_all_ones_constant_used_as_a_mask_is_invalid() {
        for source in [130, 133, 240] {
            let instrs = vec![
                with(Opcode::SAndSaveexecB32, &[("SDST", 5), ("SSRC0", source)]),
                end(),
            ];
            let function = function_of(&instrs, false);
            let mut masks = Masks::new(MASK_NODE_CAP);
            let map = evaluate(&function, &mut masks)
                .expect("classification does not refuse a lane-indexed constant");
            let invalid = first_invalid_read(&map, &function)
                .expect("a lane-indexed constant is an invalid mask");
            assert_eq!(
                (invalid.pc, invalid.name()),
                (0, "s_and_saveexec_b32"),
                "constant code {source} is invalid at the saveexec"
            );
        }

        let instrs = vec![
            with(Opcode::SAndSaveexecB32, &[("SDST", 5), ("SSRC0", 128)]),
            end(),
        ];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("zero is a mask");
        let exec = masks.leaf(input(&function, 126)).unwrap();
        assert_eq!(bit(&map, write(&function, 0, 0, 5)), Some(exec));
        assert_eq!(
            bit(&map, write(&function, 0, 0, 126)),
            Some(masks.fals().unwrap()),
            "exec & 0 is false"
        );

        let instrs = vec![
            with(Opcode::SOrSaveexecB32, &[("SDST", 5), ("SSRC0", 193)]),
            end(),
        ];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("all ones is a mask");
        assert_eq!(
            bit(&map, write(&function, 0, 0, 126)),
            Some(masks.tru().unwrap()),
            "exec | ~0 is true"
        );
    }

    #[test]
    fn unequal_wave64_halves_have_no_bit() {
        let mut masks = Masks::new(MASK_NODE_CAP);
        let exec = masks.leaf(Value(1)).unwrap();
        let compare = masks.leaf(Value(2)).unwrap();
        let narrowed = masks.and(exec, compare).unwrap();
        let low = Value(10);
        let high = Value(11);

        let mut map = MaskMap::new(true);
        map.masks.insert(low, narrowed);
        map.masks.insert(high, exec);
        map.pairs.insert(low, high);
        map.pairs.insert(high, low);
        assert_eq!(bit(&map, low), None, "lo = e & c differs from hi = e");
        assert_eq!(bit(&map, high), None);

        map.masks.insert(high, narrowed);
        assert_eq!(bit(&map, low), Some(narrowed), "equal halves have a bit");
        assert_eq!(bit(&map, high), Some(narrowed));
    }

    #[test]
    fn a_b32_op_on_one_half_of_a_wave64_mask_is_invalid() {
        let instrs = vec![
            vopc_compare(Opcode::VCmpEqU32, 128, 1),
            with(
                Opcode::SAndB32,
                &[("SDST", 5), ("SSRC0", 106), ("SSRC1", 126)],
            ),
            end(),
        ];
        let function = function_of(&instrs, true);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks)
            .expect("classification does not refuse a _b32 op on a wave64 mask half");
        let invalid = first_invalid_read(&map, &function)
            .expect("a _b32 op on one half of a wave64 mask is invalid");
        assert_eq!(
            (invalid.pc, invalid.name()),
            (1, "s_and_b32"),
            "the half-width mask op is invalid at the bitwise instruction"
        );
    }

    #[test]
    fn a_b64_mask_op_in_wave32_is_invalid() {
        let instrs = vec![
            vopc_compare(Opcode::VCmpEqU32, 128, 1),
            with(Opcode::SMovB64, &[("SDST", 8), ("SSRC0", 106)]),
            with(Opcode::SAndSaveexecB32, &[("SDST", 4), ("SSRC0", 9)]),
            end(),
        ];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks)
            .expect("classification does not refuse a _b64 mask op in wave32");
        let invalid = first_invalid_read(&map, &function)
            .expect("a _b64 mask op in wave32 is an invalid mask");
        assert_eq!(
            (invalid.pc, invalid.name()),
            (1, "s_mov_b64"),
            "the width mismatch is charged to the _b64 instruction"
        );
    }

    #[test]
    fn a_b64_data_op_in_wave32_is_not_a_mask() {
        let instrs = vec![
            with(Opcode::SAndB64, &[("SDST", 5), ("SSRC0", 0), ("SSRC1", 1)]),
            end(),
        ];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("an ordinary scalar pair does not refuse");
        assert_eq!(
            first_invalid_read(&map, &function).map(|inst| inst.pc),
            None,
            "a plain _b64 data operation is not a mask"
        );
        assert_eq!(
            bit(&map, write(&function, 0, 0, 5)),
            None,
            "the written dword is not a mask value"
        );
    }

    #[test]
    fn an_ordinary_constant_scalar_is_not_a_mask() {
        let instrs = vec![
            mov_s(5, 128),                  // s5 = 0
            sop2(Opcode::SAddU32, 6, 5, 1), // s6 = s5 + s1, a data read
            end(),
        ];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks)
            .expect("a constant that is only read as data is not a mask");
        assert_eq!(
            bit(&map, write(&function, 0, 0, 5)),
            None,
            "s5 = 0 is an ordinary scalar until something reads it as a mask"
        );

        let instrs = vec![
            mov_s(5, 128),                                               // s5 = 0
            with(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 5)]), // exec &= s5
            end(),
        ];
        let function = function_of(&instrs, false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("zero demanded as a mask is a mask");
        assert_eq!(
            bit(&map, write(&function, 0, 0, 5)),
            Some(masks.fals().unwrap()),
            "a later mask demand still resolves s5 = 0"
        );
        assert_eq!(
            bit(&map, write(&function, 0, 1, 126)),
            Some(masks.fals().unwrap()),
            "exec & 0 is false"
        );
    }

    /// One instruction, a branch to a label, or a label. Branch offsets are patched from the
    /// assembled dword positions, as the uniform path's fixtures do.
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

    /// A uniform counted loop whose loop-carried accumulator is updated by `s_and_b32`, with no
    /// EXEC, VCC, compare-as-mask or saveexec anywhere.
    fn mask_free_loop() -> Vec<Item> {
        vec![
            Item::Inst(mov_s(4, 0)), // i = s0
            Item::Inst(mov_s(5, 1)), // acc = s1
            Item::Label("header"),
            Item::Inst(with(Opcode::SCmpLtU32, &[("SSRC0", 4), ("SSRC1", 2)])), // i < bound
            Item::Branch(Opcode::SCbranchScc0, "exit"),
            Item::Inst(sop2(Opcode::SAndB32, 5, 5, 3)), // acc &= s3
            Item::Inst(sop2(Opcode::SAddU32, 4, 4, 128 + 1)), // i += 1
            Item::Branch(Opcode::SBranch, "header"),
            Item::Label("exit"),
            Item::Inst(end()),
        ]
    }

    #[test]
    fn a_mask_free_loop_is_not_a_cyclic_mask() {
        let function = function_of(&assemble(&mask_free_loop()), false);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks)
            .expect("a loop that only updates ordinary scalars is not a cyclic mask");
        let carried = function
            .blocks
            .iter()
            .flat_map(|block| &block.phis)
            .find(|phi| phi.reg == Reg::S(5))
            .expect("the loop carries s5 in its header phi");
        assert_eq!(
            bit(&map, carried.value),
            None,
            "the loop-carried s5 is an ordinary scalar, not a mask"
        );
    }

    fn phi_of(function: &ir::Function, code: u8) -> Value {
        function
            .blocks
            .iter()
            .flat_map(|block| &block.phis)
            .find(|phi| phi.reg == Reg::S(code))
            .unwrap_or_else(|| panic!("the join has an s{code} phi"))
            .value
    }

    /// A wave64 diamond whose join carries the EXEC pair. Both arms narrow EXEC to `e & c`
    /// when `restore` is true; otherwise only the fall arm does, leaving the other edge at the
    /// entry value.
    fn wave64_exec_join(restore: bool) -> Vec<Item> {
        let narrow = || {
            Item::Inst(with(
                Opcode::SAndSaveexecB64,
                &[("SDST", 8), ("SSRC0", 106)],
            ))
        };
        let mut items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 1)), // vcc = e & c
            Item::Inst(with(Opcode::SCmpEqU32, &[("SSRC0", 0), ("SSRC1", 1)])),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            narrow(),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
        ];
        items.push(if restore {
            narrow()
        } else {
            Item::Inst(mov_s(8, 0))
        });
        items.extend([
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("J"),
            // A data read of both EXEC dwords keeps the pair live at the join; the evaluator
            // does not judge the read (that is Q5's job), it only maps the phis.
            Item::Inst(sop2(Opcode::SAddU32, 10, 126, 127)),
            Item::Inst(end()),
        ]);
        items
    }

    #[test]
    fn wave64_join_halves_must_agree_on_every_edge() {
        let function = function_of(&assemble(&wave64_exec_join(true)), true);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("matching EXEC edges are accepted");
        let exec = masks.leaf(input(&function, 126)).unwrap();
        let compare = masks.leaf(write(&function, 0, 0, 106)).unwrap();
        let expected = masks.and(exec, compare).unwrap();
        assert_eq!(
            bit(&map, phi_of(&function, 126)),
            Some(expected),
            "both edges narrow EXEC to e & c"
        );
        assert_eq!(bit(&map, phi_of(&function, 127)), Some(expected));

        let function = function_of(&assemble(&wave64_exec_join(false)), true);
        let mut masks = Masks::new(MASK_NODE_CAP);
        let map = evaluate(&function, &mut masks).expect("a split pair is reported, not refused");
        assert_eq!(
            bit(&map, phi_of(&function, 126)),
            None,
            "one edge brings e & c and the other e"
        );
        assert_eq!(bit(&map, phi_of(&function, 127)), None);
    }
}
