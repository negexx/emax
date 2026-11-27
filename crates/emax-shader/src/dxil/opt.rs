// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/bitcode/opt.rs @ 4c60466140f4. Changes: selection by a named `OptProfile` instead of a pass bitmask or environment variable, fast-math and the wide-load switch are not offered, the SFI0 usage scan is exposed to the lowering, and a module the builders could not produce is left unchanged instead of panicking.

//! Clean-up of a finished module before it is written: the lowering emits one instruction after
//! another as the console code names them, and nothing stands between it and the driver's
//! compiler. Every pass here is exact: the module computes the same values and has the same
//! effects for every input.
//!
//! - Dead-code elimination: instructions without an effect whose result nothing reads are left
//!   out (the lowering computes every dword of every register a console instruction writes; a
//!   guarded write reads the register's old value whether anything reads the new one or not).
//! - Constant folding: integer arithmetic on constants is done here, and identities (`x + 0`,
//!   `x & -1`, a select between a value and itself, a cast there and back, a join of one value)
//!   give their operand. Float arithmetic is left alone: `x + 0.0` and `x * 1.0` are not `x` for
//!   every `x`.
//! - Reuse: an instruction without an effect whose operands are those of an earlier one that
//!   every path to it has run gives that one's result (a descriptor handle made again in each
//!   block, an index clamped again, a register read as a float again).
//! - Facts: in the blocks only one side of a branch leads to, the branch's condition is that
//!   side's constant, and so is what the condition was made of (both terms of an `and` that
//!   held, the opposite comparison). The lowering branches on a lane's condition and then guards
//!   each instruction behind the branch with the same condition.
//! - Loads: within a block, a read of the same place as an earlier read gives that one's result
//!   while no store, atomic, barrier or other call with an effect stands between them (another
//!   thread's unsynchronised store may fall between any two reads or before both: the title's
//!   code cannot tell which).
//!
//! Which passes run is a named [`OptProfile`], never an environment variable. [`OptProfile::Safe`]
//! is VIctory's safe set; its fast-math flag and its wide-load switch are deliberately not
//! offered (one blackened water, and a load that reaches past a view's end).

use std::collections::HashMap;

use super::bitcode::{
    Attr, Bin, Cast, Const, Func, MdDef, Module, Op, Term, Ty, TypeDef, V, for_each_operand, pred,
    successors,
};

/// Dead-code elimination.
const DEAD: u32 = 1;
/// Constants folded, identities removed.
const FOLD: u32 = 2;
/// One instruction for one value.
const REUSE: u32 = 4;
/// What a branch taken says about its condition.
const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
const LOADS: u32 = 16;
/// Not a pass over the module: in VIctory it lets the lowering of a first-lane read skip an
/// exchange that asks which half has a lane where every lane is in EXEC. It is part of the safe
/// set and has no effect on the module here.
const FIRST: u32 = 32;
/// The passes that rewrite the module.
const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS;
/// VIctory's safe set: every module pass plus [`FIRST`].
const SAFE: u32 = MODULE | FIRST;

/// Which clean-up passes [`optimise`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptProfile {
    /// Leave the module exactly as it was built.
    None,
    /// VIctory's safe set: dead-code elimination, folding, reuse, facts and loads (plus its
    /// lowering switch, which has nothing to do in this module). Its fast-math flag and its
    /// wide-load switch are deliberately not offered.
    #[default]
    Safe,
}

/// Runs the clean-up passes `profile` names.
///
/// A module whose values or indices name things that do not exist cannot come out of the
/// builders; one that does anyway is left unchanged rather than indexed past its end.
pub fn optimise(m: &mut Module, profile: OptProfile) {
    match profile {
        OptProfile::None => {}
        OptProfile::Safe => m.optimise_passes(SAFE),
    }
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// The comparison that holds exactly when `p` does not (floats 0-15, integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there, and comparisons (by
/// their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    bits: HashMap<V, bool>,
    compares: HashMap<(u8, V, V), bool>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<V>,
    compares: Vec<(u8, V, V)>,
}

/// What `v` stands for after the replacements so far. A chain longer than the module cannot be
/// a chain of replacements (a cycle would be), and the walk stops rather than loop on one.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    for _ in 0..repl.len() {
        let V::Inst(i) = v else { return v };
        match repl.get(i as usize).copied().flatten() {
            Some(r) => v = r,
            None => return v,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole run of the shader
    /// (arithmetic, handles, inputs, constant buffers, resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction (wave and quad
    /// operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    // A barrier has an effect even though its name is in the wave family: nothing may move
    // across it, and LOADS/REUSE must not treat it as a lane read or a duplicate.
    if name.starts_with("waveBarrier") {
        return Effect::Writes;
    }
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have none: they read the
        // other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

/// What the instructions a module writes use, of the features a shader declares by flag (the
/// validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
}

/// The features `m` uses over the blocks reached from the entry. Task 9 maps these fields to the
/// `SFI0` bits it passes in [`ContainerMeta::features`](super::ContainerMeta); the validator
/// rejects a shader whose declared flags do not match its instructions.
pub fn usage(m: &Module) -> Usage {
    let mut u = Usage::default();
    let reached = m.reached();
    let wide = |ty: Ty| matches!(m.types.get(ty.0 as usize), Some(TypeDef::Int(64)));
    // The first field of a handle's annotation: its kind, with the UAV bit; the second: the
    // component type and count.
    let annotation = |h: V| -> Option<(i64, i64)> {
        let V::Inst(a) = h else { return None };
        let Op::Call(f, args) = m.insts.get(a as usize).map(|inst| &inst.op)? else {
            return None;
        };
        if m.funcs.get(*f as usize)?.name != "dx.op.annotateHandle" {
            return None;
        }
        let V::Const(props) = *args.get(2)? else {
            return None;
        };
        let Const::Aggregate(fields) = &m.consts.get(props as usize)?.1 else {
            return None;
        };
        match (
            &m.consts.get(*fields.first()? as usize)?.1,
            &m.consts.get(*fields.get(1)? as usize)?.1,
        ) {
            (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
            _ => None,
        }
    };
    for (b, blk) in m.blocks.iter().enumerate() {
        if !reached[b] {
            continue;
        }
        for &i in blk.phis.iter().chain(&blk.body) {
            let Some(inst) = m.insts.get(i as usize) else {
                continue;
            };
            u.int64 |= wide(inst.ty);
            for_each_operand(&inst.op, |v| {
                u.int64 |= m.type_of(v).is_ok_and(wide);
            });
            let Op::Call(f, args) = &inst.op else {
                continue;
            };
            let name = m.funcs.get(*f as usize).map_or("", |f| f.name.as_str());
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            if name.starts_with("wave") || name.starts_with("quad") {
                u.wave_ops = true;
            } else if name == "createHandleFromHeap" {
                match args.get(2).and_then(|&s| m.int_k(s)) {
                    Some((_, 0)) => u.heap_views = true,
                    _ => u.heap_samplers = true,
                }
            } else if name.starts_with("atomic") && name.ends_with(".i64") {
                u.atomic64 = true;
            } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                u.typed_uav_loads |=
                    args.get(1)
                        .and_then(|&h| annotation(h))
                        .is_none_or(|(kind, components)| {
                            kind & 0x1000 != 0 && components >> 8 & 0xff > 1
                        });
            }
        }
    }
    u
}

/// What makes two instructions without an effect the same value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(u8, V, V),
    Cast(u8, Ty, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    Gep(Ty, V, Vec<V>),
    Load(V),
}

/// The blocks reached from the entry, each after the blocks that dominate it, and each block's
/// children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
}

impl Module {
    /// Runs the passes `passes` names ([`SAFE`]: every module pass).
    fn optimise_passes(&mut self, passes: u32) {
        if !self.consistent() {
            return;
        }
        if passes & (FOLD | REUSE | FACTS | LOADS) != 0 {
            // Values merged in one round can make two joins the same in the next (a loop's
            // registers that only go round), and a branch that goes one way leaves blocks with
            // one way in.
            for _ in 0..4 {
                let mut changed = self.merge(passes);
                if passes & FOLD != 0 {
                    changed |= self.prune();
                }
                if !changed {
                    break;
                }
            }
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
    }

    /// Whether the tables and every instruction a block names hold only in-range values, and
    /// every integer type has a width the folding can shift. The builder cannot make a module
    /// that fails this; one that does anyway is left unchanged.
    fn consistent(&self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let ty_ok = |t: Ty| (t.0 as usize) < self.types.len();
        let val_ok = |v: V| match v {
            V::Global(i) => (i as usize) < self.globals.len(),
            V::Func(i) => (i as usize) < self.funcs.len(),
            V::Const(i) => (i as usize) < self.consts.len(),
            V::Inst(i) => (i as usize) < self.insts.len(),
        };
        let tables = self.types.iter().all(|t| match t {
            TypeDef::Void | TypeDef::Float | TypeDef::Double => true,
            TypeDef::Int(bits) => (1..=64).contains(bits),
            TypeDef::Ptr(to, _) => ty_ok(*to),
            TypeDef::Array(_, of) => ty_ok(*of),
            TypeDef::Struct(_, fields) => fields.iter().all(|&t| ty_ok(t)),
            TypeDef::Func(ret, params) => ty_ok(*ret) && params.iter().all(|&t| ty_ok(t)),
        }) && self.consts.iter().all(|(t, c)| {
            ty_ok(*t)
                && match c {
                    Const::Aggregate(ids) => ids.iter().all(|&i| (i as usize) < self.consts.len()),
                    _ => true,
                }
        }) && self.globals.iter().all(|g| {
            ty_ok(g.ty) && ty_ok(g.ptr) && g.init.is_none_or(|i| (i as usize) < self.consts.len())
        }) && self.funcs.iter().all(|f| ty_ok(f.ty))
            && self.mds.iter().all(|md| match md {
                MdDef::Str(_) => true,
                MdDef::Value(t, v) => ty_ok(*t) && val_ok(*v),
                MdDef::Node(ops) => ops
                    .iter()
                    .flatten()
                    .all(|m| (m.0 as usize) < self.mds.len()),
            })
            && self
                .named
                .iter()
                .all(|(_, nodes)| nodes.iter().all(|m| (m.0 as usize) < self.mds.len()));
        if !tables {
            return false;
        }
        self.blocks.iter().all(|b| {
            let inst_ok = |&i: &u32| {
                self.insts.get(i as usize).is_some_and(|inst| {
                    ty_ok(inst.ty)
                        && match &inst.op {
                            Op::Bin(_, a, b)
                            | Op::Cmp(_, a, b)
                            | Op::Store(a, b)
                            | Op::AtomicRmw(_, a, b) => val_ok(*a) && val_ok(*b),
                            Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => val_ok(*v),
                            Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
                                val_ok(*a) && val_ok(*b) && val_ok(*c)
                            }
                            Op::Call(f, args) => {
                                (*f as usize) < self.funcs.len() && args.iter().all(|&a| val_ok(a))
                            }
                            Op::Phi(inc) => inc
                                .iter()
                                .all(|&(v, from)| val_ok(v) && from < self.blocks.len()),
                            Op::Gep(t, p, idx) => {
                                ty_ok(*t) && val_ok(*p) && idx.iter().all(|&i| val_ok(i))
                            }
                        }
                })
            };
            b.phis.iter().all(inst_ok)
                && b.body.iter().all(inst_ok)
                && match b.term {
                    Some(Term::Br(t)) => t < self.blocks.len(),
                    Some(Term::CondBr(c, t, f)) => {
                        val_ok(c) && t < self.blocks.len() && f < self.blocks.len()
                    }
                    Some(Term::Ret) | None => true,
                }
        })
    }

    /// Per function: what a call of it does.
    fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what follows from it for
    /// the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, learned: &mut Learned, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits.contains_key(&v) {
            return;
        }
        facts.bits.insert(v, holds);
        learned.bits.push(v);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or` that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, learned, depth - 1);
                self.learn(b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, learned, depth - 1);
                self.learn(b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, learned, depth - 1);
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    learned.compares.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types.get(ty.0 as usize) {
            Some(TypeDef::Int(bits)) => Some(*bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = self.consts.get(i as usize)? else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as [`Module::i32`] and
    /// [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// The value instruction `i` is known to have without it, if any: a constant or an earlier
    /// value. May instead give `i` simpler operands (`changed` says so).
    fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for every `x` (a
                // negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero have no defined
                    // result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    _ => None,
                }
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks whether its constant
                // factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) = (
                    &self.consts.get(x as usize)?.1,
                    &self.consts.get(y as usize)?.1,
                ) else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3: or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                // A same-value comparison folds, except an undefined value: `undef` need not
                // equal itself (the fuzz interpreter reads it as zero, which would agree on a
                // wrong answer).
                let undef = |v: V| {
                    matches!(v, V::Const(i)
                        if matches!(self.consts.get(i as usize).map(|c| &c.1), Some(Const::Undef)))
                };
                if a == b && !undef(a) {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x).ok() == Some(ty)
                {
                    return Some(x);
                }
                None
            }
            Op::Select(c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // Under the same condition an inner select is one of its operands (two guarded
                // writes of one register in a row).
                let mut inner = false;
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1)
                    && self.int_k(t).is_some_and(|k| k.1 == 1)
                    && self.int_k(f).is_some_and(|k| k.1 == 0)
                {
                    return Some(c);
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x).ok()?;
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z).ok() == Some(ty)
                        {
                            return Some(z);
                        }
                        let V::Const(c) = x else { return None };
                        let to_float =
                            matches!(self.types.get(ty.0 as usize), Some(TypeDef::Float));
                        match self.consts.get(c as usize)?.1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z).ok() == Some(ty)
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    fn key(&self, i: u32) -> Option<Key> {
        let inst = &self.insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way round; float ones as
                // written (which NaN an operation of two NaNs gives is the hardware's choice by
                // operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                Key::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => Key::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => Key::Select(*c, *t, *f),
            Op::Extract(a, n) => Key::Extract(*a, *n),
            Op::Call(f, args) => Key::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => Key::Load(*p),
            _ => return None,
        })
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`] and [`LOADS`]: one walk over the dominator tree. Returns
    /// whether anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let tree = self.dominator_tree();
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed (those of the blocks above
        // it in the tree, and its own so far).
        let mut known: HashMap<Key, V> = HashMap::new();
        // The reads of the block being walked since its last store.
        let mut read: HashMap<Key, V> = HashMap::new();
        let mut facts = Facts::default();
        // The constants a fact stands for: only FACTS ever learns one, so only FACTS needs them
        // interned.
        let yn = (passes & FACTS != 0).then(|| (self.bool(true), self.bool(false)));
        enum Step {
            Enter(usize),
            Leave(Vec<Key>, Learned),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(keys, learned) => {
                    for k in keys {
                        known.remove(&k);
                    }
                    for v in learned.bits {
                        facts.bits.remove(&v);
                    }
                    for k in learned.compares {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let mut added = Vec::new();
            // Reached from one block alone, by one side of its branch: the condition is that
            // side's, here and in every block below.
            let mut learned = Learned::default();
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| match (facts.bits.get(&v), yn) {
                (Some(true), Some((yes, _))) => yes,
                (Some(false), Some((_, no))) => no,
                _ => v,
            };
            read.clear();
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                let mut joins: HashMap<Vec<(usize, V)>, V> = HashMap::new();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = incoming
                        .iter()
                        .map(|&(v, from)| (from, resolve(&repl, v)))
                        .collect();
                    key.sort();
                    // The type too: an undefined value of one type is not that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) => {
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                    && let Some((yes, no)) = yn
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(&effects, i);
                if passes & REUSE != 0
                    && class == Effect::Pure
                    && let Some(key) = self.key(i)
                {
                    if let Some(&first) = known.get(&key) {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    known.insert(key.clone(), V::Inst(i));
                    added.push(key);
                }
                // Reads of memory, and wave operations (the same lanes run the whole block):
                // the block's own earlier one.
                if passes & LOADS != 0
                    && matches!(class, Effect::Reads | Effect::Lanes)
                    && let Some(key) = self.key(i)
                {
                    if let Some(&first) = read.get(&key) {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    read.insert(key, V::Inst(i));
                }
                if class == Effect::Writes {
                    read.clear();
                }
                kept.push(i);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = known_bit(&facts, resolve(&repl, c));
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(added, learned));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement (joins read values from
        // blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken loses the branching
    /// block's values at its joins, and so do the joins of blocks that nothing reaches any more.
    /// Returns whether a branch changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// Dead-code elimination: keeps the instructions with an effect, the branch conditions, and
    /// what they read, transitively; the rest leave their blocks. Blocks no branch reaches are
    /// emptied (they are not written).
    fn drop_dead(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        self.narrow_raw_loads(&live);
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    /// A live `dx.op.rawBufferLoad` whose result only live `Extract`s read, of components 0 to 3,
    /// asks for components 0 up to the highest one read and no more (its mask, argument 4). The
    /// same values reach every read; dwords nothing reads are not asked for, so a load near a
    /// view's end does not reach past it for them. Any other read of the result (the status,
    /// component 4, or the whole value) leaves the mask alone.
    fn narrow_raw_loads(&mut self, live: &[bool]) {
        // Per load: the highest component read, or `None` once something else reads it.
        let mut most: HashMap<u32, Option<u32>> = HashMap::new();
        let loads: Vec<u32> = (0..self.insts.len() as u32)
            .filter(|&i| {
                live[i as usize]
                    && matches!(&self.insts[i as usize].op, Op::Call(f, args)
                        if args.len() == 6 && self.funcs[*f as usize].name.starts_with("dx.op.rawBufferLoad"))
            })
            .collect();
        if loads.is_empty() {
            return;
        }
        for &i in &loads {
            most.insert(i, Some(0));
        }
        for (i, inst) in self.insts.iter().enumerate() {
            if !live[i] {
                continue;
            }
            match &inst.op {
                Op::Extract(V::Inst(src), n) if most.contains_key(src) => {
                    if let Some(entry) = most.get_mut(src) {
                        *entry = match *entry {
                            Some(m) if *n <= 3 => Some(m.max(*n)),
                            _ => None,
                        };
                    }
                }
                op => for_each_operand(op, |v| {
                    if let V::Inst(src) = v
                        && let Some(entry) = most.get_mut(&src)
                    {
                        *entry = None;
                    }
                }),
            }
        }
        for i in loads {
            let Some(Some(m)) = most.get(&i).copied() else {
                continue;
            };
            let want = (1u8 << (m + 1)) - 1;
            let Op::Call(_, args) = &self.insts[i as usize].op else {
                continue;
            };
            let V::Const(c) = args[4] else { continue };
            let Const::Int(old) = self.consts[c as usize].1 else {
                continue;
            };
            // Only ever fewer components, never a different set.
            if (old as u8) & want != want || old as u8 == want {
                continue;
            }
            let mask = self.i8(want);
            if let Op::Call(_, args) = &mut self.insts[i as usize].op {
                args[4] = mask;
            }
        }
    }

    /// A constant table no remaining load reads leaves the module (the validator refuses an
    /// internal declaration nothing uses). Shared memory stays declared whether it is read or
    /// not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Some(inst) = self.insts.get(i as usize) {
                    for_each_operand(&inst.op, |v| {
                        if let V::Global(g) = v
                            && let Some(slot) = used.get_mut(g as usize)
                        {
                            *slot = true;
                        }
                    });
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md
                && let Some(slot) = used.get_mut(*g as usize)
            {
                *slot = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used.get(g as usize).copied().unwrap_or(false) => {
                V::Global(new[g as usize])
            }
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator refuses an external
    /// function nothing uses); the others keep their order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Some(Op::Call(f, _)) = self.insts.get(i as usize).map(|inst| &inst.op) {
                    if let Some(slot) = used.get_mut(*f as usize) {
                        *slot = true;
                    }
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md
                && let Some(slot) = used.get_mut(*f as usize)
            {
                *slot = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used.get(*f as usize).copied().unwrap_or(false)
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md
                && used.get(*f as usize).copied().unwrap_or(false)
            {
                *f = new[*f as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxil::bitcode::{Attr, Bin, Cast, Const, Op, Term, V, pred, write_bitcode};

    // The tests in this module are reused from VIctory (github.com/fxceless/victory-fork,
    // GPL-3.0-or-later), crates/victory-shader/src/emit/bitcode/opt.rs @ 4c60466140f4, except
    // the tests whose first comment marks them as emax's. Every expected value is computed in
    // the test or hand-derived in a comment; none was captured from the console SDK's compiler.

    /// `main` with one block and a function of each kind of effect.
    struct Kit {
        m: Module,
        b: usize,
        pure: V,
        reads: V,
        writes: V,
    }

    fn kit() -> Kit {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let pure = m.function("dx.op.binary.i32", fty, Some(Attr::ReadNone), false);
        let reads = m.function("dx.op.bufferLoad.i32", fty, Some(Attr::ReadOnly), false);
        let writes = m.function("dx.op.bufferStore.i32", fty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let b = m.new_block();
        Kit {
            m,
            b,
            pure,
            reads,
            writes,
        }
    }

    fn body(m: &Module, b: usize) -> usize {
        m.blocks[b].body.len()
    }

    #[test]
    fn unread_results_without_effect_are_dropped() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let Kit {
            mut m,
            b,
            pure,
            reads,
            writes,
        } = kit();
        let (one, two) = (m.i32(1), m.i32(2));
        let used = m.call(b, reads, vec![one, two]).expect("a read");
        let dead = m.call(b, reads, vec![two, one]).expect("a read");
        let chain = m.bin(b, Bin::Add, dead, one).expect("an add");
        let _unread = m.call(b, pure, vec![chain, two]).expect("a call");
        // A store's result is unread and stays, with what it reads.
        let kept = m.bin(b, Bin::Add, used, two).expect("an add");
        m.call(b, writes, vec![kept, one]).expect("a store");
        m.terminate(b, Term::Ret).expect("a return");
        m.optimise_passes(DEAD);
        assert_eq!(body(&m, b), 3, "the load, the add and the store");
        write_bitcode(&m).expect("the module writes");
    }

    /// A raw load of four dwords of which only the first two are read asks for two; one whose
    /// status (component 4) is read keeps its mask.
    #[test]
    fn raw_loads_ask_only_for_the_dwords_read() {
        // VIctory opt.rs @ 4c60466140f4; 3 is the mask of components 0 and 1, hand-derived.
        let mut m = Module::default();
        let (i32t, i8t, f32t, void) = (m.int(32), m.int(8), m.float(), m.void());
        let ret = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);
        let fty = m.func_ty(ret, vec![i32t, i32t, i32t, i32t, i8t, i32t]);
        m.ptr(fty);
        let load = m.function("dx.op.rawBufferLoad.f32", fty, Some(Attr::ReadOnly), false);
        let sty = m.func_ty(void, vec![f32t]);
        m.ptr(sty);
        let store = m.function("dx.op.store", sty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let b = m.new_block();
        let (op, zero, four, all) = (m.i32(139), m.i32(0), m.i32(4), m.i8(15));
        let narrowed = m
            .call(b, load, vec![op, zero, zero, zero, all, four])
            .expect("a load");
        let kept = m
            .call(b, load, vec![op, zero, four, zero, all, four])
            .expect("a load");
        for (r, n) in [(narrowed, 0), (narrowed, 1), (kept, 0)] {
            let x = m.extract(b, r, n).expect("a component");
            m.call(b, store, vec![x]).expect("a store");
        }
        let status = m.extract(b, kept, 4).expect("the status");
        let as_f = m.cast(b, Cast::Bitcast, status, f32t).expect("a bitcast");
        m.call(b, store, vec![as_f]).expect("a store");
        m.terminate(b, Term::Ret).expect("a return");
        m.optimise_passes(DEAD);
        let mask = |m: &Module, v: V| {
            let V::Inst(i) = v else {
                panic!("a call result")
            };
            let Op::Call(_, args) = &m.insts[i as usize].op else {
                panic!("a call")
            };
            let V::Const(c) = args[4] else {
                panic!("a mask constant")
            };
            let Const::Int(k) = m.consts[c as usize].1 else {
                panic!("an integer mask")
            };
            k
        };
        assert_eq!(mask(&m, narrowed), 3, "components 0 and 1");
        assert_eq!(mask(&m, kept), 15, "its status is read");
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn branch_conditions_and_phi_cycles() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let (zero, one) = (m.i32(0), m.i32(1));
        let (head, exit) = (m.new_block(), m.new_block());
        m.terminate(b, Term::Br(head)).expect("a branch");
        // A counter that decides the branch, and a register that only feeds itself round the
        // loop.
        let count = m.phi(head, i32t).expect("a phi");
        let idle = m.phi(head, i32t).expect("a phi");
        let next = m.bin(head, Bin::Add, count, one).expect("an add");
        let idle_next = m.call(head, reads, vec![idle, one]).expect("a read");
        let more = m.cmp(head, pred::IULT, next, one).expect("a compare");
        m.terminate(head, Term::CondBr(more, head, exit))
            .expect("a branch");
        m.set_phi(count, vec![(zero, b), (next, head)])
            .expect("phi inputs");
        m.set_phi(idle, vec![(zero, b), (idle_next, head)])
            .expect("phi inputs");
        m.call(exit, writes, vec![zero, one]).expect("a store");
        m.terminate(exit, Term::Ret).expect("a return");
        m.optimise_passes(DEAD);
        assert_eq!(m.blocks[head].phis.len(), 1, "the counter");
        assert_eq!(body(&m, head), 2, "the step and the test");
        assert_eq!(body(&m, exit), 1);
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn wave_operations_have_no_effect_of_their_own() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let mut k = kit();
        let i32t = k.m.int(32);
        let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
        let first = k.m.function(
            "dx.op.waveReadLaneFirst.i32",
            fty,
            Some(Attr::NoUnwind),
            false,
        );
        let barrier =
            k.m.function("dx.op.barrier", fty, Some(Attr::NoDuplicate), false);
        let one = k.m.i32(1);
        k.m.call(k.b, first, vec![one, one]).expect("a wave read");
        k.m.call(k.b, barrier, vec![one, one]).expect("a barrier");
        k.m.terminate(k.b, Term::Ret).expect("a return");
        k.m.optimise_passes(DEAD);
        assert_eq!(body(&k.m, k.b), 1, "the barrier");
        // The declarations nothing calls any more are gone, and the call that stayed names its
        // function by the new number.
        let names: Vec<&str> = k.m.funcs.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["main", "dx.op.barrier"]);
        let Op::Call(f, _) = k.m.insts[k.m.blocks[k.b].body[0] as usize].op else {
            panic!("a call")
        };
        assert_eq!(k.m.funcs[f as usize].name, "dx.op.barrier");
        write_bitcode(&k.m).expect("the module writes");
    }

    /// The operands of each store left in block `b`.
    fn stores(m: &Module, b: usize) -> Vec<Vec<V>> {
        m.blocks[b]
            .body
            .iter()
            .filter_map(|&i| match &m.insts[i as usize].op {
                Op::Call(g, args) if m.funcs[*g as usize].name.contains("Store") => {
                    Some(args.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn constants_and_identities_fold() {
        // VIctory opt.rs @ 4c60466140f4; the folded constants are hand-derived (see above).
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (i32t, f32t) = (m.int(32), m.float());
        let (zero, one, all) = (m.i32(0), m.i32(1), m.i32(u32::MAX));
        let x = m.call(b, reads, vec![one, one]).expect("a read");
        // x + 0, -1 & x, x >> 0, x * 1, x | x: all x.
        let a = m.bin(b, Bin::Add, x, zero).expect("an add");
        let a = m.bin(b, Bin::And, all, a).expect("an and");
        let a = m.bin(b, Bin::LShr, a, zero).expect("a shift");
        let a = m.bin(b, Bin::Mul, a, one).expect("a multiply");
        let a = m.bin(b, Bin::Or, a, a).expect("an or");
        // There and back.
        let f = m.cast(b, Cast::Bitcast, a, f32t).expect("a bitcast");
        let a = m.cast(b, Cast::Bitcast, f, i32t).expect("a bitcast");
        // Constants, hand-derived: 262168 >> 16 = 4 and 4 & 127 = 4; -8 >>s 1 = -4.
        let k = m.i32(262168);
        let sixteen = m.i32(16);
        let k = m.bin(b, Bin::LShr, k, sixteen).expect("a shift");
        let k127 = m.i32(127);
        let k = m.bin(b, Bin::And, k, k127).expect("an and");
        let minus8 = m.i32(-8i32 as u32);
        let s = m.bin(b, Bin::AShr, minus8, one).expect("a shift");
        // A shift by the width is left alone.
        let k32 = m.i32(32);
        let wide = m.bin(b, Bin::Shl, one, k32).expect("a shift");
        // A select between a value and itself, and on a constant.
        let c = m.cmp(b, pred::IULT, zero, one).expect("a compare");
        let sel = m.select(b, c, a, wide).expect("a select");
        let same = m.select(b, c, sel, sel).expect("a select");
        m.call(b, writes, vec![same, k]).expect("a store");
        m.call(b, writes, vec![s, wide]).expect("a store");
        m.terminate(b, Term::Ret).expect("a return");
        m.optimise_passes(FOLD | DEAD);
        assert_eq!(body(&m, b), 4, "the read, the wide shift and two stores");
        let four = m.i32(4);
        let minus4 = m.i32(-4i32 as u32);
        let stores = stores(&m, b);
        assert_eq!(stores, [vec![x, four], vec![minus4, wide]]);
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn float_arithmetic_is_not_folded() {
        // VIctory opt.rs @ 4c60466140f4; the comparisons are hand-derived (1 < 2, NaN).
        let Kit {
            mut m, b, writes, ..
        } = kit();
        let f32t = m.float();
        let fty = m.func_ty(f32t, vec![f32t, f32t]);
        let input = m.function("dx.op.loadInput.f32", fty, Some(Attr::ReadNone), false);
        let (zero, one, two) = (m.f32(0), m.f32(1.0f32.to_bits()), m.f32(2.0f32.to_bits()));
        let x = m.call(b, input, vec![zero, zero]).expect("an input");
        let y = m.call(b, input, vec![one, one]).expect("an input");
        let a = m.bin(b, Bin::Add, x, zero).expect("an add");
        let p = m.bin(b, Bin::Mul, a, one).expect("a multiply");
        // The same sum the other way round is another instruction.
        let xy = m.bin(b, Bin::Add, x, y).expect("an add");
        let yx = m.bin(b, Bin::Add, y, x).expect("an add");
        // Constants compare here (hand-derived): 1 < 2, and nothing equals a NaN.
        let nan = m.f32(f32::NAN.to_bits());
        let lt = m.cmp(b, pred::OLT, one, two).expect("a compare");
        let eq = m.cmp(b, pred::OEQ, nan, nan).expect("a compare");
        let une = m.cmp(b, pred::UNE, nan, one).expect("a compare");
        let sel = m.select(b, lt, xy, yx).expect("a select");
        let sel = m.select(b, eq, p, sel).expect("a select");
        let sel = m.select(b, une, sel, p).expect("a select");
        m.call(b, writes, vec![sel, p]).expect("a store");
        m.terminate(b, Term::Ret).expect("a return");
        m.optimise_passes(SAFE);
        // Two inputs, x + 0.0, * 1.0, x + y and the store: y + x and the selects are gone.
        assert_eq!(body(&m, b), 6);
        assert_eq!(stores(&m, b), [[xy, p]]);
        write_bitcode(&m).expect("the module writes");
    }

    /// entry: `c = x < y`, branch to `then` or `other`, which join.
    struct Diamond {
        k: Kit,
        x: V,
        y: V,
        c: V,
        then: usize,
        other: usize,
        join: usize,
    }

    fn diamond() -> Diamond {
        let mut k = kit();
        let (one, two) = (k.m.i32(1), k.m.i32(2));
        let x = k.m.call(k.b, k.reads, vec![one, one]).expect("a read");
        let y = k.m.call(k.b, k.reads, vec![two, two]).expect("a read");
        let c = k.m.cmp(k.b, pred::IULT, x, y).expect("a compare");
        let (then, other, join) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
        k.m.terminate(k.b, Term::CondBr(c, then, other))
            .expect("a branch");
        k.m.terminate(then, Term::Br(join)).expect("a branch");
        k.m.terminate(other, Term::Br(join)).expect("a branch");
        k.m.terminate(join, Term::Ret).expect("a return");
        Diamond {
            k,
            x,
            y,
            c,
            then,
            other,
            join,
        }
    }

    #[test]
    fn a_value_is_reused_below_its_block_and_not_beside_it() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    pure,
                    writes,
                    ..
                },
            x,
            y,
            then,
            other,
            join,
            ..
        } = diamond();
        // The entry's value again in a branch; a branch's value again in the other branch and in
        // the join (neither is on every path).
        let top = m.call(b, pure, vec![x, y]).expect("a call");
        m.call(b, writes, vec![top, top]).expect("a store");
        let again = m.call(then, pure, vec![x, y]).expect("a call");
        let side = m.bin(then, Bin::Add, y, x).expect("an add");
        m.call(then, writes, vec![again, side]).expect("a store");
        let beside = m.bin(other, Bin::Add, x, y).expect("an add");
        m.call(other, writes, vec![beside, beside])
            .expect("a store");
        let after = m.bin(join, Bin::Add, x, y).expect("an add");
        m.call(join, writes, vec![after, after]).expect("a store");
        m.optimise_passes(REUSE);
        assert_eq!(stores(&m, then), [[top, side]]);
        assert_eq!(body(&m, then), 2);
        assert_eq!(body(&m, other), 2);
        assert_eq!(body(&m, join), 2);
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn a_branch_taken_says_what_its_condition_is() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            c,
            then,
            other,
            join,
        } = diamond();
        let three = m.i32(3);
        let d = m.call(b, reads, vec![three, three]).expect("a read");
        let d = m.cmp(b, pred::NE, d, three).expect("a compare");
        // Behind the branch: the condition again (a guard), its opposite comparison, and a
        // guarded write.
        let guard = m.bin(then, Bin::And, c, d).expect("an and");
        let old = m.select(then, guard, x, y).expect("a select");
        let not = m.cmp(then, pred::IUGE, x, y).expect("a compare");
        let new = m.select(then, not, y, old).expect("a select");
        m.call(then, writes, vec![new, new]).expect("a store");
        let kept = m.select(other, c, x, y).expect("a select");
        m.call(other, writes, vec![kept, kept]).expect("a store");
        // After the join nothing is known.
        let open = m.select(join, c, x, y).expect("a select");
        m.call(join, writes, vec![open, open]).expect("a store");
        m.optimise_passes(FOLD | FACTS);
        // then: select(d, x, y) and the store; other: y is stored.
        assert_eq!(body(&m, then), 2);
        let V::Inst(sel) = stores(&m, then)[0][0] else {
            panic!("a select")
        };
        assert!(matches!(m.insts[sel as usize].op, Op::Select(g, a, z) if (g, a, z) == (d, x, y)));
        assert_eq!(stores(&m, other), [[y, y]]);
        assert_eq!(body(&m, join), 2);
        write_bitcode(&m).expect("the module writes");

        // Both terms of an `and` that held hold behind it.
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            c,
            ..
        } = diamond();
        let three = m.i32(3);
        let d = m.call(b, reads, vec![three, three]).expect("a read");
        let d = m.cmp(b, pred::NE, d, three).expect("a compare");
        let both = m.bin(b, Bin::And, c, d).expect("an and");
        let (inner, out) = (m.new_block(), m.new_block());
        m.terminate(b, Term::CondBr(both, inner, out))
            .expect("a branch");
        let a = m.select(inner, c, x, y).expect("a select");
        let z = m.select(inner, d, a, y).expect("a select");
        m.call(inner, writes, vec![z, z]).expect("a store");
        m.terminate(inner, Term::Br(out)).expect("a branch");
        // Where the `and` did not hold either term may.
        let w = m.select(out, d, x, y).expect("a select");
        m.call(out, writes, vec![w, w]).expect("a store");
        m.terminate(out, Term::Ret).expect("a return");
        m.optimise_passes(FOLD | FACTS);
        assert_eq!(stores(&m, inner), [[x, x]]);
        assert_eq!(body(&m, out), 2);
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn a_branch_on_a_constant_goes_one_way() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let Diamond {
            k: Kit { mut m, writes, .. },
            x,
            y,
            c,
            then,
            other,
            join,
        } = diamond();
        let i32t = m.int(32);
        // Behind the branch the same test again: its other side is never run, and the join behind
        // it has one value.
        let (deep, never, meet) = (m.new_block(), m.new_block(), m.new_block());
        m.terminate(then, Term::CondBr(c, deep, never))
            .expect("a branch");
        m.terminate(deep, Term::Br(meet)).expect("a branch");
        m.call(never, writes, vec![y, y]).expect("a store");
        m.terminate(never, Term::Br(meet)).expect("a branch");
        let p = m.phi(meet, i32t).expect("a phi");
        m.set_phi(p, vec![(x, deep), (y, never)])
            .expect("phi inputs");
        m.call(meet, writes, vec![p, p]).expect("a store");
        m.terminate(meet, Term::Br(join)).expect("a branch");
        let q = m.phi(join, i32t).expect("a phi");
        m.set_phi(q, vec![(p, meet), (y, other)])
            .expect("phi inputs");
        m.call(join, writes, vec![q, q]).expect("a store");
        m.optimise_passes(SAFE);
        assert!(matches!(m.blocks[then].term, Some(Term::Br(t)) if t == deep));
        assert_eq!(stores(&m, meet), [[x, x]]);
        assert!(m.blocks[meet].phis.is_empty());
        assert_eq!(body(&m, never), 0, "emptied: nothing reaches it");
        let Op::Phi(incoming) = &m.insts[m.blocks[join].phis[0] as usize].op else {
            panic!("a phi")
        };
        assert_eq!(incoming, &vec![(x, meet), (y, other)]);
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn a_read_is_reused_within_its_block_until_a_store() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            then,
            ..
        } = diamond();
        let i32t = m.int(32);
        // The entry reads (1, 1) for x: again in the entry it is x; in the next block it is read
        // again.
        let one = m.i32(1);
        let again = m.call(b, reads, vec![one, one]).expect("a read");
        m.call(b, writes, vec![again, y]).expect("a store");
        let after = m.call(b, reads, vec![one, one]).expect("a read");
        let twice = m.call(b, reads, vec![one, one]).expect("a read");
        let sum = m.bin(b, Bin::Add, after, twice).expect("an add");
        m.call(b, writes, vec![sum, sum]).expect("a store");
        let below = m.call(then, reads, vec![one, one]).expect("a read");
        m.call(then, writes, vec![below, below]).expect("a store");
        // A constant buffer cannot change: one load for the function.
        let cfty = m.func_ty(i32t, vec![i32t, i32t]);
        let cb = m.function(
            "dx.op.cbufferLoadLegacy.i32",
            cfty,
            Some(Attr::ReadOnly),
            false,
        );
        let top = m.call(b, cb, vec![one, one]).expect("a load");
        m.call(b, writes, vec![top, top]).expect("a store");
        let under = m.call(then, cb, vec![one, one]).expect("a load");
        m.call(then, writes, vec![under, under]).expect("a store");
        m.optimise_passes(REUSE | LOADS);
        let stored = stores(&m, b);
        assert_eq!(stored[0], [x, y], "the second read is the first");
        let V::Inst(sum) = stored[1][0] else {
            panic!("an add")
        };
        assert!(
            matches!(m.insts[sum as usize].op, Op::Bin(Bin::Add, a, z) if a == after && z == after),
            "read again after the store, once"
        );
        assert_eq!(stored[2], [top, top]);
        assert_eq!(stores(&m, then), [vec![below, below], vec![top, top]]);
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn a_join_of_one_value_and_two_equal_joins() {
        // VIctory opt.rs @ 4c60466140f4; the expectation is structural.
        let Diamond {
            k: Kit { mut m, writes, .. },
            x,
            y,
            then,
            other,
            join,
            ..
        } = diamond();
        let i32t = m.int(32);
        let one = m.phi(join, i32t).expect("a phi");
        m.set_phi(one, vec![(x, then), (x, other)])
            .expect("phi inputs");
        let p = m.phi(join, i32t).expect("a phi");
        m.set_phi(p, vec![(x, then), (y, other)])
            .expect("phi inputs");
        let q = m.phi(join, i32t).expect("a phi");
        m.set_phi(q, vec![(y, other), (x, then)])
            .expect("phi inputs");
        m.call(join, writes, vec![one, p]).expect("a store");
        let sum = m.bin(join, Bin::Add, p, q).expect("an add");
        m.call(join, writes, vec![sum, q]).expect("a store");
        m.optimise_passes(FOLD | REUSE);
        assert_eq!(
            m.blocks[join].phis,
            [match p {
                V::Inst(i) => i,
                _ => unreachable!(),
            }]
        );
        let stores = stores(&m, join);
        assert_eq!(stores[0], [x, p]);
        assert_eq!(stores[1][1], p);
        write_bitcode(&m).expect("the module writes");
    }

    // ---- the passes against an interpreter, on random programs ----

    /// Runs `m` on `inputs`: the stores it makes, in order (and how it ended). Reads a value
    /// before its definition ran: a panic.
    fn run(m: &Module, inputs: &[u32]) -> Vec<(String, Vec<u64>)> {
        let mut vals: Vec<Option<u64>> = vec![None; m.insts.len()];
        let mut memory = [0u64; 16];
        let mut trace = Vec::new();
        let eval = |vals: &[Option<u64>], v: V| -> u64 {
            match v {
                V::Inst(i) => vals[i as usize].expect("a value defined before its use"),
                V::Const(c) => {
                    match (&m.consts[c as usize].1, m.int_bits(m.consts[c as usize].0)) {
                        (Const::Int(x), Some(bits)) => *x as u64 & mask(bits),
                        (Const::Float(bits), _) => u64::from(*bits),
                        _ => 0,
                    }
                }
                _ => panic!("a global or function as a value"),
            }
        };
        let (mut b, mut from) = (0usize, usize::MAX);
        for _ in 0..4000 {
            let blk = &m.blocks[b];
            // Joins take their values together, before any is assigned.
            let joined: Vec<(u32, u64)> = blk
                .phis
                .iter()
                .map(|&p| {
                    let Op::Phi(incoming) = &m.insts[p as usize].op else {
                        panic!("a join")
                    };
                    let v = incoming
                        .iter()
                        .find(|x| x.1 == from)
                        .expect("a value for the edge taken");
                    (p, eval(&vals, v.0))
                })
                .collect();
            for (p, x) in joined {
                vals[p as usize] = Some(x);
            }
            for &i in &blk.body {
                let inst = &m.insts[i as usize];
                let bits = m.int_bits(inst.ty);
                let float = |x: u64| f32::from_bits(x as u32);
                let r = match &inst.op {
                    Op::Bin(op, x, y) => {
                        let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                        match bits {
                            Some(bits) => {
                                let r = match op {
                                    Bin::Add => x.wrapping_add(y),
                                    Bin::Sub => x.wrapping_sub(y),
                                    Bin::Mul => x.wrapping_mul(y),
                                    Bin::And => x & y,
                                    Bin::Or => x | y,
                                    Bin::Xor => x ^ y,
                                    Bin::Shl => x << y,
                                    Bin::LShr => x >> y,
                                    Bin::AShr => (signed(bits, x) >> y) as u64,
                                    _ => panic!("no divisions here"),
                                };
                                r & mask(bits)
                            }
                            None => {
                                let (x, y) = (float(x), float(y));
                                let r = match op {
                                    Bin::Add => x + y,
                                    Bin::Sub => x - y,
                                    _ => x * y,
                                };
                                u64::from(r.to_bits())
                            }
                        }
                    }
                    Op::Cmp(p, x, y) => {
                        let wide = m.int_bits(m.type_of(*x).expect("a value's type"));
                        let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                        let holds = match wide {
                            Some(bits) => {
                                let (sx, sy) = (signed(bits, x), signed(bits, y));
                                match *p {
                                    pred::EQ => x == y,
                                    pred::NE => x != y,
                                    pred::IUGT => x > y,
                                    pred::IUGE => x >= y,
                                    pred::IULT => x < y,
                                    pred::IULE => x <= y,
                                    pred::SGT => sx > sy,
                                    pred::SGE => sx >= sy,
                                    pred::SLT => sx < sy,
                                    _ => sx <= sy,
                                }
                            }
                            None => {
                                let (x, y) = (float(x), float(y));
                                if x.is_nan() || y.is_nan() {
                                    p & 8 != 0
                                } else {
                                    (p & 1 != 0 && x == y)
                                        || (p & 2 != 0 && x > y)
                                        || (p & 4 != 0 && x < y)
                                }
                            }
                        };
                        u64::from(holds)
                    }
                    Op::Select(c, t, f) => {
                        if eval(&vals, *c) != 0 {
                            eval(&vals, *t)
                        } else {
                            eval(&vals, *f)
                        }
                    }
                    Op::Cast(op, x) => {
                        let from_bits = m.int_bits(m.type_of(*x).expect("a value's type"));
                        let x = eval(&vals, *x);
                        match (op, from_bits, bits) {
                            (Cast::Bitcast, _, _) => x,
                            (Cast::ZExt, _, _) => x,
                            (Cast::SExt, Some(f), Some(t)) => signed(f, x) as u64 & mask(t),
                            (Cast::Trunc, _, Some(t)) => x & mask(t),
                            _ => panic!("a cast the generator does not make"),
                        }
                    }
                    Op::Call(f, args) => {
                        let a: Vec<u64> = args.iter().map(|&v| eval(&vals, v)).collect();
                        let name = m.funcs[*f as usize].name.as_str();
                        match name {
                            "dx.op.loadInput.i32" => {
                                u64::from(inputs[(a[0] ^ a[1]) as usize % inputs.len()])
                            }
                            "dx.op.binary.i32" => a[0].min(a[1]),
                            "dx.op.cbufferLoadLegacy.i32" => u64::from(
                                inputs[a[0] as usize % inputs.len()].rotate_left(a[1] as u32 & 31),
                            ),
                            "dx.op.bufferLoad.i32" => memory[(a[0] ^ a[1]) as usize % 16],
                            "dx.op.waveReadLaneFirst.i32" => a[0] ^ a[1],
                            _ => {
                                memory[a[0] as usize % 16] = a[1];
                                trace.push((name.to_owned(), a));
                                0
                            }
                        }
                    }
                    _ => panic!("an instruction the generator does not make"),
                };
                vals[i as usize] = Some(r);
            }
            from = b;
            b = match blk.term.expect("a terminator") {
                Term::Ret => {
                    trace.push(("ret".into(), Vec::new()));
                    return trace;
                }
                Term::Br(t) => t,
                Term::CondBr(c, t, f) => {
                    if eval(&vals, c) != 0 {
                        t
                    } else {
                        f
                    }
                }
            };
        }
        trace.push(("still running".into(), Vec::new()));
        trace
    }

    /// A random structured program over a few registers, as the lowering makes them: every
    /// register joined at every join, conditions tested again behind their branch, values
    /// computed again.
    struct Gen {
        k: Kit,
        rng: u64,
        regs: Vec<V>,
        conds: Vec<V>,
        cur: usize,
        input: V,
        table: V,
        wave: V,
        /// The operands of the block's last read (to read the place again, and to store to it).
        last: Option<(V, V)>,
    }

    impl Gen {
        fn next(&mut self, n: u64) -> u64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            (self.rng >> 11) % n
        }

        fn reg(&mut self) -> V {
            let n = self.next(self.regs.len() as u64) as usize;
            self.regs[n]
        }

        /// A register or a small constant.
        fn value(&mut self) -> V {
            match self.next(4) {
                0 => {
                    let k = [0u32, 1, 2, 31, u32::MAX, 0x8000_0000, 7][self.next(7) as usize];
                    self.k.m.i32(k)
                }
                _ => self.reg(),
            }
        }

        fn cond(&mut self) -> V {
            let c = self.cur;
            let made = match self.next(6) {
                0 if !self.conds.is_empty() => {
                    let n = self.next(self.conds.len() as u64) as usize;
                    return self.conds[n];
                }
                1 if self.conds.len() > 1 => {
                    let (a, b) = (
                        self.next(self.conds.len() as u64),
                        self.next(self.conds.len() as u64),
                    );
                    let op = [Bin::And, Bin::Or, Bin::Xor][self.next(3) as usize];
                    self.k
                        .m
                        .bin(c, op, self.conds[a as usize], self.conds[b as usize])
                        .expect("a combine")
                }
                2 if !self.conds.is_empty() => {
                    let n = self.next(self.conds.len() as u64) as usize;
                    let t = self.k.m.bool(true);
                    self.k
                        .m
                        .bin(c, Bin::Xor, self.conds[n], t)
                        .expect("a negate")
                }
                _ => {
                    let p = pred::EQ + self.next(10) as u8;
                    let (x, y) = (self.reg(), self.value());
                    self.k.m.cmp(c, p, x, y).expect("a compare")
                }
            };
            self.conds.push(made);
            made
        }

        fn statement(&mut self) {
            let c = self.cur;
            let d = self.next(self.regs.len() as u64) as usize;
            let i32t = self.k.m.int(32);
            let f32t = self.k.m.float();
            let r = match self.next(14) {
                0..=3 => {
                    let op = [Bin::Add, Bin::Sub, Bin::Mul, Bin::And, Bin::Or, Bin::Xor]
                        [self.next(6) as usize];
                    let (x, y) = (self.value(), self.value());
                    self.k.m.bin(c, op, x, y).expect("an arithmetic op")
                }
                4 => {
                    let op = [Bin::Shl, Bin::LShr, Bin::AShr][self.next(3) as usize];
                    let x = self.value();
                    let by = self.next(32) as u32;
                    let by = self.k.m.i32(by);
                    self.k.m.bin(c, op, x, by).expect("a shift")
                }
                5 | 6 => {
                    // A guarded write: the old value where the guard fails.
                    let g = self.cond();
                    let x = self.value();
                    self.k
                        .m
                        .select(self.cur, g, x, self.regs[d])
                        .expect("a select")
                }
                7 => {
                    let (x, y) = (self.value(), self.value());
                    let f = [self.k.pure, self.input, self.table, self.wave][self.next(4) as usize];
                    self.k.m.call(c, f, vec![x, y]).expect("a call")
                }
                8 | 9 => {
                    let again = self.next(2) == 0;
                    let (x, y) = match self.last {
                        Some(last) if again => last,
                        _ => (self.value(), self.value()),
                    };
                    self.last = Some((x, y));
                    self.k.m.call(c, self.k.reads, vec![x, y]).expect("a read")
                }
                10 => {
                    // A store, half the time to the place read last.
                    let (mut x, y) = (self.value(), self.value());
                    let there = self.next(2) == 0;
                    if let Some((a, b)) = self.last
                        && there
                    {
                        x = self.k.m.bin(c, Bin::Xor, a, b).expect("an xor");
                    }
                    self.k
                        .m
                        .call(c, self.k.writes, vec![x, y])
                        .expect("a store");
                    return;
                }
                11 => {
                    // Float arithmetic, read back as bits.
                    let (x, y) = (self.value(), self.value());
                    let (x, y) = (
                        self.k.m.cast(c, Cast::Bitcast, x, f32t).expect("a bitcast"),
                        self.k.m.cast(c, Cast::Bitcast, y, f32t).expect("a bitcast"),
                    );
                    let op = [Bin::Add, Bin::Sub, Bin::Mul][self.next(3) as usize];
                    let f = self.k.m.bin(c, op, x, y).expect("a float op");
                    if self.next(2) == 0 {
                        let p = self.next(16) as u8;
                        let t = self.k.m.cmp(c, p, f, y).expect("a compare");
                        self.conds.push(t);
                    }
                    self.k.m.cast(c, Cast::Bitcast, f, i32t).expect("a bitcast")
                }
                12 => {
                    let g = self.cond();
                    self.k
                        .m
                        .cast(self.cur, Cast::ZExt, g, i32t)
                        .expect("a widening")
                }
                _ => {
                    let x = self.value();
                    let f = self.k.m.cast(c, Cast::Bitcast, x, f32t).expect("a bitcast");
                    self.k.m.cast(c, Cast::Bitcast, f, i32t).expect("a bitcast")
                }
            };
            self.regs[d] = r;
        }

        fn code(&mut self, depth: u32) {
            for _ in 0..1 + self.next(6) {
                match self.next(8) {
                    0 | 1 if depth > 0 => self.branch(depth - 1),
                    2 if depth > 0 => self.repeat(depth - 1),
                    _ => self.statement(),
                }
            }
        }

        /// if / else, every register joined.
        fn branch(&mut self, depth: u32) {
            let c = self.cond();
            let i32t = self.k.m.int(32);
            let (then, other, join) = (
                self.k.m.new_block(),
                self.k.m.new_block(),
                self.k.m.new_block(),
            );
            self.k
                .m
                .terminate(self.cur, Term::CondBr(c, then, other))
                .expect("a branch");
            let (before, known) = (self.regs.clone(), self.conds.len());
            self.cur = then;
            self.last = None;
            self.code(depth);
            let (then_regs, then_end) = (std::mem::replace(&mut self.regs, before), self.cur);
            self.k
                .m
                .terminate(then_end, Term::Br(join))
                .expect("a branch");
            self.conds.truncate(known);
            self.cur = other;
            self.last = None;
            if self.next(3) != 0 {
                self.code(depth);
            }
            let other_end = self.cur;
            self.k
                .m
                .terminate(other_end, Term::Br(join))
                .expect("a branch");
            self.conds.truncate(known);
            for (r, &t) in then_regs.iter().enumerate() {
                let p = self.k.m.phi(join, i32t).expect("a phi");
                self.k
                    .m
                    .set_phi(p, vec![(t, then_end), (self.regs[r], other_end)])
                    .expect("phi inputs");
                self.regs[r] = p;
            }
            self.cur = join;
            self.last = None;
        }

        /// A loop that runs at most a few times, every register joined at its head.
        fn repeat(&mut self, depth: u32) {
            let i32t = self.k.m.int(32);
            let (head, exit) = (self.k.m.new_block(), self.k.m.new_block());
            let before = self.cur;
            self.k
                .m
                .terminate(before, Term::Br(head))
                .expect("a branch");
            let entering = self.regs.clone();
            let joins: Vec<V> = (0..self.regs.len())
                .map(|_| self.k.m.phi(head, i32t).expect("a phi"))
                .collect();
            let count = self.k.m.phi(head, i32t).expect("a phi");
            self.regs = joins.clone();
            let known = self.conds.len();
            self.cur = head;
            self.last = None;
            self.code(depth);
            let one = self.k.m.i32(1);
            let next = self
                .k
                .m
                .bin(self.cur, Bin::Add, count, one)
                .expect("an add");
            let limit = 1 + self.next(3) as u32;
            let limit = self.k.m.i32(limit);
            let mut more = self
                .k
                .m
                .cmp(self.cur, pred::IULT, next, limit)
                .expect("a compare");
            if self.next(2) == 0 {
                let c = self.cond();
                more = self.k.m.bin(self.cur, Bin::And, more, c).expect("an and");
            }
            let latch = self.cur;
            self.k
                .m
                .terminate(latch, Term::CondBr(more, head, exit))
                .expect("a branch");
            for (r, &p) in joins.iter().enumerate() {
                self.k
                    .m
                    .set_phi(p, vec![(entering[r], before), (self.regs[r], latch)])
                    .expect("phi inputs");
            }
            let zero = self.k.m.i32(0);
            self.k
                .m
                .set_phi(count, vec![(zero, before), (next, latch)])
                .expect("phi inputs");
            self.conds.truncate(known);
            self.cur = exit;
            self.last = None;
        }
    }

    fn random_program(seed: u64) -> Module {
        let mut k = kit();
        let i32t = k.m.int(32);
        let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
        let input =
            k.m.function("dx.op.loadInput.i32", fty, Some(Attr::ReadNone), false);
        let table = k.m.function(
            "dx.op.cbufferLoadLegacy.i32",
            fty,
            Some(Attr::ReadOnly),
            false,
        );
        let wave = k.m.function(
            "dx.op.waveReadLaneFirst.i32",
            fty,
            Some(Attr::NoUnwind),
            false,
        );
        let b = k.b;
        let mut g = Gen {
            k,
            rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            regs: Vec::new(),
            conds: Vec::new(),
            cur: b,
            input,
            table,
            wave,
            last: None,
        };
        for r in 0..5 {
            let (x, y) = (g.k.m.i32(r), g.k.m.i32(r * 3));
            let v = g.k.m.call(b, input, vec![x, y]).expect("an input");
            g.regs.push(v);
        }
        g.code(3);
        g.code(2);
        // Every register is read at the end.
        for r in 0..g.regs.len() {
            let at = g.k.m.i32(r as u32);
            g.k.m
                .call(g.cur, g.k.writes, vec![at, g.regs[r]])
                .expect("a store");
        }
        g.k.m.terminate(g.cur, Term::Ret).expect("a return");
        g.k.m
    }

    #[test]
    fn every_pass_leaves_what_random_programs_store() {
        // VIctory opt.rs @ 4c60466140f4; the interpreter runs both modules, so the expectation
        // is self-consistent and no literal came from the console SDK's compiler.
        let mut removed = 0;
        for seed in 1..=400u64 {
            let plain = random_program(seed);
            let inputs: Vec<Vec<u32>> = (0..6u32)
                .map(|n| {
                    (0..7u32)
                        .map(|i| match n {
                            0 => 0,
                            1 => i,
                            2 => u32::MAX - i,
                            _ => {
                                (seed as u32 ^ n)
                                    .wrapping_mul(0x9E37_79B9)
                                    .rotate_left(i * 5)
                                    ^ (i << 28)
                            }
                        })
                        .collect()
                })
                .collect();
            let expected: Vec<_> = inputs.iter().map(|i| run(&plain, i)).collect();
            let written: usize = plain
                .blocks
                .iter()
                .map(|b| b.body.len() + b.phis.len())
                .sum();
            for passes in [
                DEAD,
                FOLD,
                REUSE,
                FACTS,
                LOADS,
                FOLD | FACTS,
                FOLD | REUSE | DEAD,
                SAFE,
            ] {
                let mut m = random_program(seed);
                if passes == SAFE {
                    // The public entry point, so the profile itself is what the fuzz proves.
                    optimise(&mut m, OptProfile::Safe);
                } else {
                    m.optimise_passes(passes);
                }
                for (i, want) in inputs.iter().zip(&expected) {
                    assert_eq!(&run(&m, i), want, "seed {seed}, passes {passes}");
                }
                if passes == SAFE {
                    let left: usize = m.blocks.iter().map(|b| b.body.len() + b.phis.len()).sum();
                    removed += written - left;
                }
                write_bitcode(&m).expect("the module writes");
            }
        }
        // The programs are of the wasteful kind: the passes find work.
        assert!(removed > 4000, "{removed} instructions removed");
    }

    #[test]
    fn the_none_profile_leaves_the_module_alone() {
        let Kit { mut m, b, pure, .. } = kit();
        let one = m.i32(1);
        m.call(b, pure, vec![one, one]).expect("a call");
        m.terminate(b, Term::Ret).expect("a return");
        let before = m.blocks[b].body.clone();
        let insts = m.insts.len();
        optimise(&mut m, OptProfile::None);
        assert_eq!(m.blocks[b].body, before);
        assert_eq!(m.insts.len(), insts);
    }

    #[test]
    fn the_safe_profile_runs_every_module_pass() {
        // emax's test: the profile default is the safe set, and each module pass has work to do
        // that only that pass does.
        assert_eq!(OptProfile::default(), OptProfile::Safe);
        let add_zero = |m: &Module| {
            body_count(
                m,
                |m, op| matches!(op, Op::Bin(Bin::Add, _, v) if m.int_value(*v) == Some(0)),
            )
        };
        let pure_calls = |m: &Module| {
            body_count(
                m,
                |m, op| matches!(op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.binary.i32"),
            )
        };
        let selects = |m: &Module| body_count(m, |_, op| matches!(op, Op::Select(..)));
        let reads = |m: &Module| {
            body_count(
                m,
                |m, op| matches!(op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.bufferLoad.i32"),
            )
        };

        let plain = one_of_each();
        assert_eq!(add_zero(&plain), 1);
        assert_eq!(pure_calls(&plain), 2);
        assert_eq!(selects(&plain), 1);
        assert_eq!(reads(&plain), 2);

        let mut m = one_of_each();
        optimise(&mut m, OptProfile::Safe);
        assert_eq!(add_zero(&m), 0, "FOLD: x + 0 is x");
        assert_eq!(pure_calls(&m), 1, "REUSE: the duplicate call is the first");
        assert_eq!(selects(&m), 0, "FACTS: the guard is the branch's condition");
        assert_eq!(reads(&m), 1, "LOADS: the repeated read is the first");
        write_bitcode(&m).expect("the module writes");
    }

    /// A module with one instruction for each module pass: a fold, a duplicate pure call, a
    /// guarded select behind its branch, and a repeated read.
    fn one_of_each() -> Module {
        let Kit {
            mut m,
            b,
            pure,
            reads,
            writes,
        } = kit();
        let (zero, one, two) = (m.i32(0), m.i32(1), m.i32(2));
        let x = m.call(b, pure, vec![one, two]).expect("a call");
        // REUSE: the same pure call again.
        let duplicate = m.call(b, pure, vec![one, two]).expect("a call");
        // FOLD: x + 0.
        let folded = m.bin(b, Bin::Add, x, zero).expect("an add");
        // LOADS: the same read again, with no store between.
        let first = m.call(b, reads, vec![one, one]).expect("a read");
        let again = m.call(b, reads, vec![one, one]).expect("a read");
        let cond = m.cmp(b, pred::IULT, x, first).expect("a compare");
        // FACTS: behind the branch on `cond`, the same condition guards a write.
        let (then, other, join) = (m.new_block(), m.new_block(), m.new_block());
        m.terminate(b, Term::CondBr(cond, then, other))
            .expect("a branch");
        let guarded = m.select(then, cond, folded, duplicate).expect("a select");
        m.call(then, writes, vec![guarded, duplicate])
            .expect("a store");
        m.terminate(then, Term::Br(join)).expect("a branch");
        m.call(other, writes, vec![first, again]).expect("a store");
        m.terminate(other, Term::Br(join)).expect("a branch");
        m.call(join, writes, vec![x, folded]).expect("a store");
        m.terminate(join, Term::Ret).expect("a return");
        m
    }

    /// The instructions in blocks, by `f` (the writer's body and live phis, coarsely).
    fn body_count(m: &Module, f: impl Fn(&Module, &Op) -> bool) -> usize {
        m.blocks
            .iter()
            .flat_map(|b| b.phis.iter().chain(&b.body))
            .filter_map(|&i| m.insts.get(i as usize))
            .filter(|inst| f(m, &inst.op))
            .count()
    }

    #[test]
    fn a_module_with_an_index_out_of_range_is_left_unchanged() {
        // emax's test: the builders cannot make this module; the guard must return instead of
        // indexing past the end (without it, merge or drop_dead panics).
        let Kit { mut m, b, pure, .. } = kit();
        let one = m.i32(1);
        m.call(b, pure, vec![one, one]).expect("a call");
        m.terminate(b, Term::Ret).expect("a return");
        let insts = m.insts.len();
        m.blocks[b].body.push(insts as u32);
        let malformed = m.blocks[b].body.clone();
        assert!(
            !m.consistent(),
            "the body names an instruction past the end"
        );
        optimise(&mut m, OptProfile::Safe);
        assert_eq!(m.blocks[b].body, malformed);
        assert_eq!(m.insts.len(), insts);

        // A branch past the last block is malformed too.
        let Kit { mut m, b, pure, .. } = kit();
        let one = m.i32(1);
        m.call(b, pure, vec![one, one]).expect("a call");
        m.terminate(b, Term::Ret).expect("a return");
        let past = m.blocks.len();
        m.blocks[b].term = Some(Term::Br(past));
        assert!(!m.consistent(), "the branch names a block past the end");
        optimise(&mut m, OptProfile::Safe);
        assert!(matches!(m.blocks[b].term, Some(Term::Br(t)) if t == past));
    }

    #[test]
    fn a_wave_barrier_is_not_a_lane_operation() {
        // emax's test: a barrier has an effect, so LOADS may not merge reads across it even
        // though its name is in the wave family.
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (i32t, void) = (m.int(32), m.void());
        let fty = m.func_ty(void, vec![i32t]);
        m.ptr(fty);
        let barrier = m.function("dx.op.waveBarrier", fty, Some(Attr::NoDuplicate), false);
        let one = m.i32(1);
        let op = m.i32(111);
        let first = m.call(b, reads, vec![one, one]).expect("a read");
        m.call(b, barrier, vec![op]).expect("a barrier");
        let second = m.call(b, reads, vec![one, one]).expect("a read");
        let sum = m.bin(b, Bin::Add, first, second).expect("an add");
        m.call(b, writes, vec![sum, sum]).expect("a store");
        m.terminate(b, Term::Ret).expect("a return");
        m.optimise_passes(LOADS);
        let V::Inst(sum) = stores(&m, b)[0][0] else {
            panic!("an add")
        };
        assert!(
            matches!(m.insts[sum as usize].op, Op::Bin(Bin::Add, a, z) if a != z),
            "the reads on either side of the barrier stay apart"
        );
    }

    #[test]
    fn a_comparison_of_undef_is_not_folded() {
        // emax's test for the ported guard: `icmp eq undef, undef` is not a constant.
        let Kit {
            mut m, b, writes, ..
        } = kit();
        let i32t = m.int(32);
        let undef = m.undef(i32t);
        let c = m.cmp(b, pred::EQ, undef, undef).expect("a compare");
        m.call(b, writes, vec![c, c]).expect("a store");
        m.terminate(b, Term::Ret).expect("a return");
        m.optimise_passes(FOLD);
        assert!(
            matches!(stores(&m, b)[0][0], V::Inst(i)
                if matches!(m.insts[i as usize].op, Op::Cmp(pred::EQ, _, _))),
            "the comparison of two undef values stays"
        );
    }

    #[test]
    fn merge_without_facts_interns_no_boolean_constants() {
        // emax's test for the ported hygiene fix: only FACTS needs the true and false values.
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let one = m.i32(1);
        let read = m.call(b, reads, vec![one, one]).expect("a read");
        m.call(b, writes, vec![read, read]).expect("a store");
        m.terminate(b, Term::Ret).expect("a return");
        let consts = m.consts.len();
        m.optimise_passes(LOADS);
        assert_eq!(m.consts.len(), consts);
    }

    #[test]
    fn usage_reports_wave_ops_wide_values_handles_and_64_bit_atomics() {
        // emax's test for the ported SFI0 scan: each flag the validator checks.
        let Kit { mut m, b, .. } = kit();
        let (i32t, i64t) = (m.int(32), m.int(64));
        let wide = m.int_const(i64t, 7);
        m.bin(b, Bin::Add, wide, wide).expect("a 64-bit add");
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let wave = m.function(
            "dx.op.waveReadLaneFirst.i32",
            fty,
            Some(Attr::NoUnwind),
            false,
        );
        let one = m.i32(1);
        m.call(b, wave, vec![one, one]).expect("a wave read");
        let hfty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.ptr(hfty);
        let heap = m.function(
            "dx.op.createHandleFromHeap",
            hfty,
            Some(Attr::ReadNone),
            false,
        );
        let zero = m.i32(0);
        m.call(b, heap, vec![one, zero, zero])
            .expect("a view handle");
        m.call(b, heap, vec![one, one, one])
            .expect("a sampler handle");
        let aft = m.func_ty(i64t, vec![i32t, i64t, i64t]);
        m.ptr(aft);
        let atomic = m.function("dx.op.atomicBinOp.i64", aft, Some(Attr::NoUnwind), false);
        m.call(b, atomic, vec![one, wide, wide])
            .expect("a 64-bit atomic");
        m.terminate(b, Term::Ret).expect("a return");
        let u = usage(&m);
        assert!(u.wave_ops);
        assert!(u.int64);
        assert!(u.heap_views);
        assert!(u.heap_samplers);
        assert!(u.atomic64);
        assert!(!u.typed_uav_loads, "no buffer load");
    }

    /// A buffer load through an annotated UAV handle; the second annotation field packs the
    /// component type and count.
    fn typed_load_module(components: u32) -> Module {
        let mut m = Module::default();
        let (i32t, void) = (m.int(32), m.void());
        let props_ty = m.named_struct("emax.handle", vec![i32t, i32t]);
        let fty = m.func_ty(i32t, vec![i32t, i32t, props_ty]);
        m.ptr(fty);
        let annotate = m.function("dx.op.annotateHandle", fty, Some(Attr::ReadNone), false);
        let lfty = m.func_ty(i32t, vec![i32t, i32t, i32t, i32t]);
        m.ptr(lfty);
        let load = m.function("dx.op.bufferLoad.i32", lfty, Some(Attr::ReadOnly), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let b = m.new_block();
        let zero = m.i32(0);
        let opcode = m.i32(100);
        let (uav, count) = (m.i32(0x1000), m.i32(components));
        let props = m
            .aggregate(props_ty, &[uav, count])
            .expect("handle properties");
        let handle = m
            .call(b, annotate, vec![opcode, zero, props])
            .expect("a handle");
        m.call(b, load, vec![opcode, handle, zero, zero])
            .expect("a load");
        m.terminate(b, Term::Ret).expect("a return");
        m
    }

    #[test]
    fn usage_reports_a_typed_uav_load() {
        // emax's test for the ported SFI0 scan: more than one component from a UAV is a typed
        // load; one component is not.
        assert!(usage(&typed_load_module(0x201)).typed_uav_loads);
        assert!(
            !usage(&typed_load_module(1)).typed_uav_loads,
            "one component"
        );
    }
}
