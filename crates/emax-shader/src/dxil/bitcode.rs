// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/bitcode.rs @ 4c60466140f4. Changes: typed `ShaderError::Internal` instead of panics, no fast-math or census switches, values and block indices checked against the module, and the module builder exposed for emax's lowering.

//! A DXIL module and its LLVM 3.7 bitcode, written with unabbreviated records only (the
//! format DXIL fixes; codes from LLVM's `LLVMBitCodes.h`).
//!
//! Values are symbolic while the module is built ([`V`]) and numbered when it is written:
//! functions, then constants (all at module level), then the instructions of `main` in block
//! order.

use std::collections::HashMap;

use crate::error::ShaderError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ty(pub(crate) u32);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum TypeDef {
    Void,
    Int(u32),
    Float,
    Double,
    /// Pointee and address space.
    Ptr(Ty, u32),
    Struct(Option<String>, Vec<Ty>),
    Array(u32, Ty),
    Func(Ty, Vec<Ty>),
}

/// A value: a global variable, a function, a module constant, or an instruction result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum V {
    Global(u32),
    Func(u32),
    Const(u32),
    Inst(u32),
}

/// A global variable declaration (thread-group shared memory).
pub(crate) struct Global {
    pub(crate) name: String,
    pub(crate) ty: Ty,
    /// Its pointer type.
    pub(crate) ptr: Ty,
    pub(crate) space: u32,
    /// An internal constant with this initialiser (a constant table).
    pub(crate) init: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Const {
    Int(i64),
    Float(u32),
    Undef,
    Aggregate(Vec<u32>),
}

/// LLVM binary opcodes (the same codes serve the float forms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bin {
    Add = 0,
    Sub = 1,
    Mul = 2,
    UDiv = 3,
    SDiv = 4,
    URem = 5,
    Shl = 7,
    LShr = 8,
    AShr = 9,
    And = 10,
    Or = 11,
    Xor = 12,
}

/// `atomicrmw` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rmw {
    Xchg = 0,
    Add = 1,
    Sub = 2,
    And = 3,
    Or = 5,
    Xor = 6,
    Max = 7,
    Min = 8,
    UMax = 9,
    UMin = 10,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cast {
    Trunc = 0,
    ZExt = 1,
    SExt = 2,
    FpToUi = 3,
    FpToSi = 4,
    UiToFp = 5,
    SiToFp = 6,
    Bitcast = 11,
}

/// Compare predicates: floats 0-15, integers 32-41.
pub mod pred {
    pub const FALSE: u8 = 0;
    pub const OEQ: u8 = 1;
    pub const OGT: u8 = 2;
    pub const OGE: u8 = 3;
    pub const OLT: u8 = 4;
    pub const OLE: u8 = 5;
    // Not emitted: the AMD D3D12 driver treats it as UNE, so `v_cmp_lg`
    // lowers as OLT | OGT instead.
    #[allow(dead_code)]
    pub const ONE: u8 = 6;
    pub const ORD: u8 = 7;
    pub const UNO: u8 = 8;
    pub const UEQ: u8 = 9;
    pub const UGT: u8 = 10;
    pub const UGE: u8 = 11;
    pub const ULT: u8 = 12;
    pub const ULE: u8 = 13;
    pub const UNE: u8 = 14;
    pub const TRUE: u8 = 15;
    pub const EQ: u8 = 32;
    pub const NE: u8 = 33;
    pub const IUGT: u8 = 34;
    pub const IUGE: u8 = 35;
    pub const IULT: u8 = 36;
    pub const IULE: u8 = 37;
    pub const SGT: u8 = 38;
    pub const SGE: u8 = 39;
    pub const SLT: u8 = 40;
    pub const SLE: u8 = 41;
}

#[derive(Debug, Clone)]
pub(crate) enum Op {
    Bin(Bin, V, V),
    Cast(Cast, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    /// Filled in later: (value, block).
    Phi(Vec<(V, usize)>),
    /// `getelementptr` over the pointee type, from a pointer.
    Gep(Ty, V, Vec<V>),
    Load(V),
    /// Pointer, value.
    Store(V, V),
    AtomicRmw(Rmw, V, V),
    /// Pointer, expected, new; returns `{i32, i1}`.
    CmpXchg(V, V, V),
}

#[derive(Debug, Clone)]
pub(crate) struct Inst {
    pub(crate) ty: Ty,
    pub(crate) op: Op,
}

#[derive(Debug, Clone, Copy)]
pub enum Term {
    Br(usize),
    CondBr(V, usize, usize),
    Ret,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Block {
    pub(crate) phis: Vec<u32>,
    pub(crate) body: Vec<u32>,
    pub(crate) term: Option<Term>,
}

/// Function attributes of a `dx.op` declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attr {
    ReadNone = 1,
    NoUnwind = 2,
    ReadOnly = 3,
    /// Barriers.
    NoDuplicate = 4,
}

pub(crate) struct Func {
    pub(crate) name: String,
    pub(crate) ty: Ty,
    pub(crate) attr: Option<Attr>,
    pub(crate) body: bool,
}

/// A metadata node operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Md(pub(crate) u32);

pub(crate) enum MdDef {
    Str(String),
    Value(Ty, V),
    Node(Vec<Option<Md>>),
}

#[derive(Default)]
pub struct Module {
    pub(crate) types: Vec<TypeDef>,
    pub(crate) type_ids: HashMap<TypeDef, u32>,
    pub(crate) consts: Vec<(Ty, Const)>,
    pub(crate) const_ids: HashMap<(Ty, Const), u32>,
    pub(crate) globals: Vec<Global>,
    pub(crate) funcs: Vec<Func>,
    pub(crate) func_ids: HashMap<String, u32>,
    pub(crate) insts: Vec<Inst>,
    pub(crate) blocks: Vec<Block>,
    pub(crate) mds: Vec<MdDef>,
    pub(crate) named: Vec<(String, Vec<Md>)>,
}

impl Module {
    pub(crate) fn ty(&mut self, def: TypeDef) -> Ty {
        if let Some(&t) = self.type_ids.get(&def) {
            return Ty(t);
        }
        let t = self.types.len() as u32;
        self.types.push(def.clone());
        self.type_ids.insert(def, t);
        Ty(t)
    }

    pub fn void(&mut self) -> Ty {
        self.ty(TypeDef::Void)
    }
    pub fn int(&mut self, bits: u32) -> Ty {
        self.ty(TypeDef::Int(bits))
    }
    pub fn float(&mut self) -> Ty {
        self.ty(TypeDef::Float)
    }
    pub fn double(&mut self) -> Ty {
        self.ty(TypeDef::Double)
    }
    pub fn ptr(&mut self, to: Ty) -> Ty {
        self.ty(TypeDef::Ptr(to, 0))
    }
    pub fn ptr_in(&mut self, to: Ty, space: u32) -> Ty {
        self.ty(TypeDef::Ptr(to, space))
    }
    pub fn array(&mut self, n: u32, of: Ty) -> Ty {
        self.ty(TypeDef::Array(n, of))
    }
    pub fn named_struct(&mut self, name: &str, fields: Vec<Ty>) -> Ty {
        self.ty(TypeDef::Struct(Some(name.into()), fields))
    }
    pub fn func_ty(&mut self, ret: Ty, params: Vec<Ty>) -> Ty {
        self.ty(TypeDef::Func(ret, params))
    }

    fn is_void(&self, t: Ty) -> Result<bool, ShaderError> {
        match self.types.get(t.0 as usize) {
            Some(TypeDef::Void) => Ok(true),
            Some(_) => Ok(false),
            None => Err(ShaderError::internal("a type id out of range")),
        }
    }

    pub(crate) fn constant(&mut self, ty: Ty, c: Const) -> V {
        if let Some(&i) = self.const_ids.get(&(ty, c.clone())) {
            return V::Const(i);
        }
        let i = self.consts.len() as u32;
        self.consts.push((ty, c.clone()));
        self.const_ids.insert((ty, c), i);
        V::Const(i)
    }

    pub fn int_const(&mut self, ty: Ty, v: i64) -> V {
        self.constant(ty, Const::Int(v))
    }
    pub fn i32(&mut self, v: u32) -> V {
        let t = self.int(32);
        self.int_const(t, i64::from(v as i32))
    }
    pub fn i8(&mut self, v: u8) -> V {
        let t = self.int(8);
        self.int_const(t, i64::from(v as i8))
    }
    pub fn bool(&mut self, v: bool) -> V {
        let t = self.int(1);
        self.int_const(t, -i64::from(v))
    }
    pub fn f32(&mut self, bits: u32) -> V {
        let t = self.float();
        self.constant(t, Const::Float(bits))
    }
    pub fn undef(&mut self, ty: Ty) -> V {
        self.constant(ty, Const::Undef)
    }
    /// A constant struct or array of constants.
    pub fn aggregate(&mut self, ty: Ty, fields: &[V]) -> Result<V, ShaderError> {
        let mut ids = Vec::with_capacity(fields.len());
        for field in fields {
            match field {
                V::Const(i) => ids.push(*i),
                _ => return Err(ShaderError::internal("an aggregate of a non-constant")),
            }
        }
        Ok(self.constant(ty, Const::Aggregate(ids)))
    }

    /// The value of an integer constant; `None` for anything else.
    pub fn int_value(&self, v: V) -> Option<i64> {
        match v {
            V::Const(i) => match self.consts.get(i as usize).map(|c| &c.1) {
                Some(Const::Int(x)) => Some(*x),
                _ => None,
            },
            _ => None,
        }
    }

    /// Gives constant `old` the content of `new` (both stay valid).
    pub fn replace_const(&mut self, old: V, new: V) -> Result<(), ShaderError> {
        let (V::Const(o), V::Const(n)) = (old, new) else {
            return Err(ShaderError::internal(
                "replacing a value that is not a constant",
            ));
        };
        let replacement = self
            .consts
            .get(n as usize)
            .cloned()
            .ok_or_else(|| ShaderError::internal("a constant value out of range"))?;
        let slot = self
            .consts
            .get_mut(o as usize)
            .ok_or_else(|| ShaderError::internal("a constant value out of range"))?;
        *slot = replacement;
        Ok(())
    }

    /// A function declaration (or `main` with `body`), found by name.
    pub fn function(&mut self, name: &str, ty: Ty, attr: Option<Attr>, body: bool) -> V {
        if let Some(&i) = self.func_ids.get(name) {
            return V::Func(i);
        }
        let i = self.funcs.len() as u32;
        self.funcs.push(Func {
            name: name.into(),
            ty,
            attr,
            body,
        });
        self.func_ids.insert(name.into(), i);
        V::Func(i)
    }

    /// An external global of type `ty` in address space `space` (DXIL declares thread-group
    /// shared memory this way).
    pub fn global(&mut self, name: &str, ty: Ty, space: u32) -> V {
        let ptr = self.ptr_in(ty, space);
        self.globals.push(Global {
            name: name.into(),
            ty,
            ptr,
            space,
            init: None,
        });
        V::Global(self.globals.len() as u32 - 1)
    }

    /// An internal constant global initialised with the constant `init`.
    pub fn constant_global(&mut self, name: &str, init: V) -> Result<V, ShaderError> {
        let V::Const(i) = init else {
            return Err(ShaderError::internal(
                "a global initialised with a non-constant",
            ));
        };
        let ty = self
            .consts
            .get(i as usize)
            .map(|c| c.0)
            .ok_or_else(|| ShaderError::internal("a constant value out of range"))?;
        let g = self.global(name, ty, 0);
        if let V::Global(n) = g {
            self.globals[n as usize].init = Some(i);
        }
        Ok(g)
    }

    pub fn new_block(&mut self) -> usize {
        self.blocks.push(Block::default());
        self.blocks.len() - 1
    }

    pub fn type_of(&self, v: V) -> Result<Ty, ShaderError> {
        match v {
            V::Global(i) => self
                .globals
                .get(i as usize)
                .map(|g| g.ptr)
                .ok_or_else(|| ShaderError::internal("a global value out of range")),
            V::Const(i) => self
                .consts
                .get(i as usize)
                .map(|c| c.0)
                .ok_or_else(|| ShaderError::internal("a constant value out of range")),
            V::Inst(i) => self
                .insts
                .get(i as usize)
                .map(|inst| inst.ty)
                .ok_or_else(|| ShaderError::internal("an instruction value out of range")),
            V::Func(i) => {
                let t = self
                    .funcs
                    .get(i as usize)
                    .map(|f| f.ty)
                    .ok_or_else(|| ShaderError::internal("a function value out of range"))?;
                self.type_ids
                    .get(&TypeDef::Ptr(t, 0))
                    .copied()
                    .map(Ty)
                    .ok_or_else(|| {
                        ShaderError::internal("a function pointer type was not interned")
                    })
            }
        }
    }

    fn push(&mut self, block: usize, ty: Ty, op: Op) -> Result<V, ShaderError> {
        let i = self.insts.len() as u32;
        self.insts.push(Inst { ty, op });
        self.blocks
            .get_mut(block)
            .ok_or_else(|| {
                ShaderError::internal("an instruction added to a block that does not exist")
            })?
            .body
            .push(i);
        Ok(V::Inst(i))
    }

    pub fn bin(&mut self, block: usize, op: Bin, a: V, b: V) -> Result<V, ShaderError> {
        let ty = self.type_of(a)?;
        self.push(block, ty, Op::Bin(op, a, b))
    }
    pub fn cast(&mut self, block: usize, op: Cast, v: V, to: Ty) -> Result<V, ShaderError> {
        self.push(block, to, Op::Cast(op, v))
    }
    pub fn cmp(&mut self, block: usize, pred: u8, a: V, b: V) -> Result<V, ShaderError> {
        let t = self.int(1);
        self.push(block, t, Op::Cmp(pred, a, b))
    }
    pub fn select(&mut self, block: usize, c: V, t: V, f: V) -> Result<V, ShaderError> {
        let ty = self.type_of(t)?;
        self.push(block, ty, Op::Select(c, t, f))
    }
    pub fn extract(&mut self, block: usize, agg: V, index: u32) -> Result<V, ShaderError> {
        let agg_ty = self.type_of(agg)?;
        let ty = match self.types.get(agg_ty.0 as usize) {
            Some(TypeDef::Struct(_, fields)) => *fields
                .get(index as usize)
                .ok_or_else(|| ShaderError::internal("a struct field that does not exist"))?,
            Some(TypeDef::Array(_, ty)) => *ty,
            _ => return Err(ShaderError::internal("an extract from a non-aggregate")),
        };
        self.push(block, ty, Op::Extract(agg, index))
    }
    pub fn call(&mut self, block: usize, f: V, args: Vec<V>) -> Result<V, ShaderError> {
        let V::Func(i) = f else {
            return Err(ShaderError::internal("a call of a non-function"));
        };
        let func_ty = self
            .funcs
            .get(i as usize)
            .map(|func| func.ty)
            .ok_or_else(|| ShaderError::internal("a call to a function that does not exist"))?;
        let ret = match self.types.get(func_ty.0 as usize) {
            Some(TypeDef::Func(ret, _)) => *ret,
            _ => {
                return Err(ShaderError::internal(
                    "a function value without a function type",
                ));
            }
        };
        self.push(block, ret, Op::Call(i, args))
    }
    /// A phi at the top of `block`; incoming values come with [`Module::set_phi`].
    pub fn phi(&mut self, block: usize, ty: Ty) -> Result<V, ShaderError> {
        let i = self.insts.len() as u32;
        self.insts.push(Inst {
            ty,
            op: Op::Phi(Vec::new()),
        });
        self.blocks
            .get_mut(block)
            .ok_or_else(|| ShaderError::internal("a phi added to a block that does not exist"))?
            .phis
            .push(i);
        Ok(V::Inst(i))
    }
    /// The address of element `index` of the array `ptr` points to.
    pub fn element(&mut self, block: usize, ptr: V, index: V) -> Result<V, ShaderError> {
        let ptr_ty = self.type_of(ptr)?;
        let (arr, space) = match self.types.get(ptr_ty.0 as usize) {
            Some(TypeDef::Ptr(arr, space)) => (*arr, *space),
            _ => return Err(ShaderError::internal("an element of a non-pointer")),
        };
        let elem = match self.types.get(arr.0 as usize) {
            Some(TypeDef::Array(_, elem)) => *elem,
            _ => return Err(ShaderError::internal("an element of a non-array")),
        };
        let ty = self.ptr_in(elem, space);
        let zero = self.i32(0);
        self.push(block, ty, Op::Gep(arr, ptr, vec![zero, index]))
    }
    pub fn load(&mut self, block: usize, ptr: V) -> Result<V, ShaderError> {
        let ptr_ty = self.type_of(ptr)?;
        let ty = match self.types.get(ptr_ty.0 as usize) {
            Some(TypeDef::Ptr(ty, _)) => *ty,
            _ => return Err(ShaderError::internal("a load from a non-pointer")),
        };
        self.push(block, ty, Op::Load(ptr))
    }
    pub fn store(&mut self, block: usize, ptr: V, value: V) -> Result<(), ShaderError> {
        let void = self.void();
        self.push(block, void, Op::Store(ptr, value)).map(|_| ())
    }
    pub fn atomic(&mut self, block: usize, op: Rmw, ptr: V, value: V) -> Result<V, ShaderError> {
        let ty = self.type_of(value)?;
        self.push(block, ty, Op::AtomicRmw(op, ptr, value))
    }
    /// The old value of a compare-exchange.
    pub fn cmpxchg(&mut self, block: usize, ptr: V, expected: V, new: V) -> Result<V, ShaderError> {
        let value_ty = self.type_of(new)?;
        let i1 = self.int(1);
        let pair = self.ty(TypeDef::Struct(None, vec![value_ty, i1]));
        let r = self.push(block, pair, Op::CmpXchg(ptr, expected, new))?;
        self.extract(block, r, 0)
    }

    pub fn set_phi(&mut self, phi: V, incoming: Vec<(V, usize)>) -> Result<(), ShaderError> {
        let V::Inst(i) = phi else {
            return Err(ShaderError::internal("a phi that is not an instruction"));
        };
        for &(_, block) in &incoming {
            if block >= self.blocks.len() {
                return Err(ShaderError::internal(
                    "a phi incoming from a block that does not exist",
                ));
            }
        }
        let inst = self
            .insts
            .get_mut(i as usize)
            .ok_or_else(|| ShaderError::internal("a phi value out of range"))?;
        if !matches!(inst.op, Op::Phi(_)) {
            return Err(ShaderError::internal(
                "incoming values set on a non-phi instruction",
            ));
        }
        inst.op = Op::Phi(incoming);
        Ok(())
    }
    pub fn terminate(&mut self, block: usize, t: Term) -> Result<(), ShaderError> {
        let bad_target = match t {
            Term::Br(target) => target >= self.blocks.len(),
            Term::CondBr(_, target, other) => {
                target >= self.blocks.len() || other >= self.blocks.len()
            }
            Term::Ret => false,
        };
        if bad_target {
            return Err(ShaderError::internal(
                "a branch to a block that does not exist",
            ));
        }
        self.blocks
            .get_mut(block)
            .ok_or_else(|| {
                ShaderError::internal("a terminator added to a block that does not exist")
            })?
            .term = Some(t);
        Ok(())
    }

    pub fn md_str(&mut self, s: &str) -> Md {
        self.mds.push(MdDef::Str(s.into()));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn md_value(&mut self, v: V) -> Result<Md, ShaderError> {
        let ty = self.type_of(v)?;
        self.mds.push(MdDef::Value(ty, v));
        Ok(Md(self.mds.len() as u32 - 1))
    }
    pub fn md_node(&mut self, ops: Vec<Option<Md>>) -> Md {
        self.mds.push(MdDef::Node(ops));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn named_md(&mut self, name: &str, nodes: Vec<Md>) {
        self.named.push((name.into(), nodes));
    }

    /// The blocks reached from the entry: the ones `write` lays out.
    pub(crate) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    /// Which instructions are written: every body instruction, the branch conditions, and
    /// whatever they read, transitively (a phi nothing reads is dropped). A worklist visits
    /// each instruction once, so a long chain of merges costs one pass, not one pass per merge.
    pub(crate) fn live(&self) -> Vec<bool> {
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
        for b in &self.blocks {
            for &i in &b.body {
                mark(&mut live, &mut work, V::Inst(i));
            }
            if let Some(Term::CondBr(c, ..)) = b.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        live
    }

    fn write(&self) -> Result<Vec<u8>, ShaderError> {
        if self.blocks.is_empty() {
            return Err(ShaderError::internal("a module with no blocks"));
        }
        let mut w = Writer::default();
        w.bytes(b"BC\xC0\xDE")?;
        w.enter(MODULE_BLOCK, 3)?;
        w.record(1, &[1])?; // VERSION: relative value ids

        // Attribute groups 1-4 and one list per group.
        w.enter(PARAMATTR_GROUP_BLOCK, 3)?;
        for (id, kinds) in [
            (1, &[18u64, 20][..]),
            (2, &[18]),
            (3, &[18, 21]),
            (4, &[12, 18]),
        ] {
            let mut r = vec![id, 0xFFFF_FFFF];
            for &k in kinds {
                r.extend([0, k]);
            }
            w.record(3, &r)?;
        }
        w.exit()?;
        w.enter(PARAMATTR_BLOCK, 3)?;
        for id in 1..=4 {
            w.record(2, &[id])?;
        }
        w.exit()?;

        w.enter(TYPE_BLOCK, 4)?;
        w.record(1, &[self.types.len() as u64])?;
        for t in &self.types {
            match t {
                TypeDef::Void => w.record(2, &[])?,
                TypeDef::Float => w.record(3, &[])?,
                TypeDef::Double => w.record(4, &[])?,
                TypeDef::Int(b) => w.record(7, &[u64::from(*b)])?,
                TypeDef::Ptr(p, space) => w.record(8, &[u64::from(p.0), u64::from(*space)])?,
                TypeDef::Array(n, e) => w.record(11, &[u64::from(*n), u64::from(e.0)])?,
                TypeDef::Struct(name, fields) => {
                    let mut r = vec![0];
                    r.extend(fields.iter().map(|f| u64::from(f.0)));
                    match name {
                        Some(n) => {
                            w.record(19, &chars(n))?;
                            w.record(20, &r)?;
                        }
                        None => w.record(18, &r)?,
                    }
                }
                TypeDef::Func(ret, params) => {
                    let mut r = vec![0, u64::from(ret.0)];
                    r.extend(params.iter().map(|p| u64::from(p.0)));
                    w.record(21, &r)?;
                }
            }
        }
        w.exit()?;

        w.record(2, &chars("dxil-ms-dx"))?;
        w.record(
            3,
            &chars(
                "e-m:e-p:32:32-i1:32-i8:32-i16:32-i32:32-i64:64-f16:32-f32:32-f64:64-n8:16:32:64",
            ),
        )?;
        let first_const = (self.globals.len() + self.funcs.len()) as u64;
        for g in &self.globals {
            // [type, address space << 2 | explicit type | constant, init id
            // + 1, linkage (external 0, internal 3), log2 alignment + 1,
            // section]
            let (constant, init, linkage) = match g.init {
                Some(i) => (1, first_const + u64::from(i) + 1, 3),
                None => (0, 0, 0),
            };
            w.record(
                7,
                &[
                    u64::from(g.ty.0),
                    u64::from(g.space) << 2 | 2 | constant,
                    init,
                    linkage,
                    3,
                    0,
                ],
            )?;
        }
        for f in &self.funcs {
            // [type, cc, isproto, linkage, paramattr, align, section,
            // visibility, gc, unnamed_addr, prologue, dllstorage, comdat, prefix]
            let attr = f.attr.map_or(0, |a| a as u64);
            w.record(
                8,
                &[
                    u64::from(f.ty.0),
                    0,
                    u64::from(!f.body),
                    0,
                    attr,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            )?;
        }

        // Value ids: globals, functions, constants, instructions.
        let globals = self.globals.len() as u32;
        let funcs = globals + self.funcs.len() as u32;
        let const_id = |i: u32| u64::from(funcs + i);
        w.enter(CONSTANTS_BLOCK, 4)?;
        let mut current = None;
        for (ty, c) in &self.consts {
            if current != Some(*ty) {
                w.record(1, &[u64::from(ty.0)])?;
                current = Some(*ty);
            }
            match c {
                Const::Undef => w.record(3, &[])?,
                Const::Int(v) => w.record(4, &[signed(*v)])?,
                Const::Float(bits) => w.record(6, &[u64::from(*bits)])?,
                Const::Aggregate(ids) => {
                    let r: Vec<u64> = ids.iter().map(|&i| const_id(i)).collect();
                    w.record(7, &r)?;
                }
            }
        }
        w.exit()?;

        // Phis nothing reads are left out (one register per phi makes many).
        let live = self.live();

        // Blocks are laid out in reverse postorder, so every block follows
        // its forward predecessors (drivers take a branch to an earlier
        // block for a loop's back edge).
        let succs = |b: usize| successors(self.blocks[b].term);
        let mut seen = vec![false; self.blocks.len()];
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
        let mut pos = vec![u64::MAX; self.blocks.len()];
        for (n, &b) in post.iter().enumerate() {
            pos[b] = n as u64;
        }
        // An empty latch (only a branch back to its loop header) is folded
        // into its one predecessor, so the exiting block is the latch as in
        // DXC's loops; the AMD driver hangs on divergent loops otherwise.
        let mut preds = vec![Vec::new(); self.blocks.len()];
        for &b in &post {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        let mut fold = vec![None; self.blocks.len()];
        for &b in &post {
            let blk = &self.blocks[b];
            if let (Some(Term::Br(h)), true, [p]) = (
                blk.term,
                blk.phis.is_empty() && blk.body.is_empty(),
                &preds[b][..],
            ) && pos[h] < pos[b]
                && !succs(*p).contains(&h)
            {
                fold[b] = Some((*p, h));
            }
        }
        let layout: Vec<usize> = post.into_iter().filter(|&b| fold[b].is_none()).collect();
        let mut pos = vec![u64::MAX; self.blocks.len()];
        for (n, &b) in layout.iter().enumerate() {
            pos[b] = n as u64;
        }
        // Branch targets and phi blocks through folded latches. A phi edge from a block the
        // writer does not lay out would become `u64::MAX`, a block index no module has; refuse
        // the module as a broken writer invariant instead of emitting it.
        let target = |t: usize| fold[t].map_or(pos[t], |(_, h)| pos[h]);
        let from = |b: usize| -> Result<u64, ShaderError> {
            let p = fold[b].map_or(pos[b], |(p, _)| pos[p]);
            if p == u64::MAX {
                return Err(ShaderError::internal(
                    "a phi incoming from a block that is not written",
                ));
            }
            Ok(p)
        };

        // Instruction value ids, in layout order.
        let base = funcs + self.consts.len() as u32;
        let mut ids = vec![u32::MAX; self.insts.len()];
        let mut next = base;
        for b in layout.iter().map(|&b| &self.blocks[b]) {
            for &i in b.phis.iter().filter(|&&i| live[i as usize]).chain(&b.body) {
                if !self.is_void(self.insts[i as usize].ty)? {
                    ids[i as usize] = next;
                    next += 1;
                }
            }
        }
        let abs = |v: V| -> Result<u32, ShaderError> {
            match v {
                V::Global(i) => Ok(i),
                V::Func(i) => Ok(globals + i),
                V::Const(i) => Ok(funcs + i),
                V::Inst(i) => {
                    let id = ids.get(i as usize).copied().ok_or_else(|| {
                        ShaderError::internal("an instruction value out of range")
                    })?;
                    if id == u32::MAX {
                        Err(ShaderError::internal("a use of a void value"))
                    } else {
                        Ok(id)
                    }
                }
            }
        };

        w.enter(METADATA_BLOCK, 3)?;
        for m in &self.mds {
            match m {
                MdDef::Str(s) => w.record(1, &chars(s))?,
                MdDef::Value(ty, v) => w.record(2, &[u64::from(ty.0), u64::from(abs(*v)?)])?,
                MdDef::Node(ops) => {
                    let r: Vec<u64> = ops
                        .iter()
                        .map(|o| o.map_or(0, |m| u64::from(m.0) + 1))
                        .collect();
                    w.record(3, &r)?;
                }
            }
        }
        for (name, nodes) in &self.named {
            w.record(4, &chars(name))?;
            let r: Vec<u64> = nodes.iter().map(|m| u64::from(m.0)).collect();
            w.record(10, &r)?;
        }
        w.exit()?;
        // The metadata kinds an LLVM 3.7 module declares, as DXC writes them.
        w.enter(METADATA_BLOCK, 3)?;
        for (id, kind) in [
            "dbg",
            "tbaa",
            "prof",
            "fpmath",
            "range",
            "tbaa.struct",
            "invariant.load",
            "alias.scope",
            "noalias",
            "nontemporal",
            "llvm.mem.parallel_loop_access",
            "nonnull",
            "dereferenceable",
            "dereferenceable_or_null",
        ]
        .into_iter()
        .enumerate()
        {
            let mut r = vec![id as u64];
            r.extend(chars(kind));
            w.record(6, &r)?;
        }
        w.exit()?;

        w.enter(VALUE_SYMTAB_BLOCK, 4)?;
        let names = self.globals.iter().map(|g| &g.name);
        for (i, name) in names.chain(self.funcs.iter().map(|f| &f.name)).enumerate() {
            let mut r = vec![i as u64];
            r.extend(chars(name));
            w.record(1, &r)?;
        }
        w.exit()?;

        w.enter(FUNCTION_BLOCK, 4)?;
        w.record(1, &[layout.len() as u64])?;
        let mut inst_id = base;
        // The operands of variable-length records, reused across them.
        let mut r: Vec<u64> = Vec::new();
        for b in layout.iter().map(|&b| &self.blocks[b]) {
            for &i in b.phis.iter().filter(|&&i| live[i as usize]).chain(&b.body) {
                let inst = &self.insts[i as usize];
                let rel = |v: V| -> Result<u64, ShaderError> {
                    let a = abs(v)?;
                    if a >= inst_id {
                        return Err(ShaderError::internal("a forward reference outside a phi"));
                    }
                    Ok(u64::from(inst_id - a))
                };
                match &inst.op {
                    Op::Bin(op, a, b) => w.record(2, &[rel(*a)?, rel(*b)?, *op as u64])?,
                    Op::Cast(op, v) => {
                        w.record(3, &[rel(*v)?, u64::from(inst.ty.0), *op as u64])?
                    }
                    Op::Cmp(p, a, b) => w.record(28, &[rel(*a)?, rel(*b)?, u64::from(*p)])?,
                    Op::Select(c, t, f) => w.record(29, &[rel(*t)?, rel(*f)?, rel(*c)?])?,
                    Op::Extract(a, idx) => w.record(26, &[rel(*a)?, u64::from(*idx)])?,
                    Op::Call(f, args) => {
                        r.clear();
                        r.extend([
                            0,
                            1 << 15,
                            u64::from(
                                self.funcs
                                    .get(*f as usize)
                                    .ok_or_else(|| {
                                        ShaderError::internal(
                                            "a call to a function that does not exist",
                                        )
                                    })?
                                    .ty
                                    .0,
                            ),
                        ]);
                        r.push(rel(V::Func(*f))?);
                        for &a in args {
                            r.push(rel(a)?);
                        }
                        w.record(34, &r)?;
                    }
                    Op::Phi(incoming) => {
                        r.clear();
                        r.push(u64::from(inst.ty.0));
                        for &(v, b) in incoming {
                            let a = abs(v)?;
                            r.push(signed(i64::from(inst_id) - i64::from(a)));
                            r.push(from(b)?);
                        }
                        w.record(16, &r)?;
                    }
                    Op::Gep(ty, p, idx) => {
                        r.clear();
                        r.extend([0, u64::from(ty.0), rel(*p)?]);
                        for &i in idx {
                            r.push(rel(i)?);
                        }
                        w.record(43, &r)?;
                    }
                    // Alignment 4 (log2 + 1), not volatile.
                    Op::Load(p) => w.record(20, &[rel(*p)?, u64::from(inst.ty.0), 3, 0])?,
                    Op::Store(p, v) => w.record(44, &[rel(*p)?, rel(*v)?, 3, 0])?,
                    // Sequentially consistent, across threads.
                    Op::AtomicRmw(op, p, v) => {
                        w.record(38, &[rel(*p)?, rel(*v)?, *op as u64, 0, 6, 1])?
                    }
                    Op::CmpXchg(p, c, n) => {
                        w.record(46, &[rel(*p)?, rel(*c)?, rel(*n)?, 0, 6, 1, 6, 0])?;
                    }
                }
                if !self.is_void(inst.ty)? {
                    inst_id += 1;
                }
            }
            match b
                .term
                .ok_or_else(|| ShaderError::internal("an unterminated block"))?
            {
                Term::Ret => w.record(10, &[])?,
                Term::Br(t) => w.record(11, &[target(t)])?,
                Term::CondBr(c, t, f) => {
                    let a = abs(c)?;
                    if a >= inst_id {
                        return Err(ShaderError::internal(
                            "a branch condition that is not yet defined",
                        ));
                    }
                    w.record(11, &[target(t), target(f), u64::from(inst_id - a)])?;
                }
            }
        }
        w.exit()?;
        w.exit()?;
        Ok(w.finish())
    }
}

/// The module as bitcode.
pub fn write_bitcode(m: &Module) -> Result<Vec<u8>, ShaderError> {
    m.write()
}

const MODULE_BLOCK: u64 = 8;
const PARAMATTR_BLOCK: u64 = 9;
const PARAMATTR_GROUP_BLOCK: u64 = 10;
const CONSTANTS_BLOCK: u64 = 11;
const FUNCTION_BLOCK: u64 = 12;
const VALUE_SYMTAB_BLOCK: u64 = 14;
const METADATA_BLOCK: u64 = 15;
const TYPE_BLOCK: u64 = 17;

/// Calls `f` with every value `op` reads, in operand order.
pub(crate) fn for_each_operand(op: &Op, mut f: impl FnMut(V)) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            f(*a);
            f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            f(*a);
            f(*b);
            f(*c);
        }
        Op::Call(_, args) => args.iter().copied().for_each(f),
        Op::Phi(inc) => inc.iter().for_each(|x| f(x.0)),
        Op::Gep(_, p, idx) => {
            f(*p);
            idx.iter().copied().for_each(f);
        }
    }
}

/// A block's successors (at most two), without allocating.
pub(crate) struct Succs {
    to: [usize; 2],
    len: usize,
}

impl std::ops::Deref for Succs {
    type Target = [usize];
    fn deref(&self) -> &[usize] {
        &self.to[..self.len]
    }
}

pub(crate) fn successors(term: Option<Term>) -> Succs {
    match term {
        Some(Term::Br(t)) => Succs { to: [t, 0], len: 1 },
        Some(Term::CondBr(_, t, f)) => Succs { to: [t, f], len: 2 },
        _ => Succs { to: [0, 0], len: 0 },
    }
}

fn chars(s: &str) -> Vec<u64> {
    s.bytes().map(u64::from).collect()
}

/// LLVM's signed VBR operand: magnitude shifted left, sign in bit 0.
fn signed(v: i64) -> u64 {
    if v >= 0 {
        (v as u64) << 1
    } else {
        (v.unsigned_abs() << 1) | 1
    }
}

/// The bitstream: little-endian 32-bit words filled from bit 0.
#[derive(Default)]
struct Writer {
    words: Vec<u32>,
    cur: u64,
    bits: u32,
    /// Per open block: abbreviation width, index of its length word.
    stack: Vec<(u32, usize)>,
}

impl Writer {
    fn width(&self) -> u32 {
        self.stack.last().map_or(2, |b| b.0)
    }

    fn emit(&mut self, v: u64, width: u32) -> Result<(), ShaderError> {
        if width < 64 && v >> width != 0 {
            return Err(ShaderError::internal(
                "a bitstream value does not fit its width",
            ));
        }
        self.cur |= v << self.bits;
        self.bits += width;
        while self.bits >= 32 {
            self.words.push(self.cur as u32);
            self.cur >>= 32;
            self.bits -= 32;
        }
        Ok(())
    }

    fn vbr(&mut self, mut v: u64, width: u32) -> Result<(), ShaderError> {
        if width == 0 || width >= 64 {
            return Err(ShaderError::internal("a VBR width out of range"));
        }
        let hi = 1u64 << (width - 1);
        while v >= hi {
            self.emit(v & (hi - 1) | hi, width)?;
            v >>= width - 1;
        }
        self.emit(v, width)
    }

    fn align(&mut self) {
        if self.bits > 0 {
            self.words.push(self.cur as u32);
            self.cur = 0;
            self.bits = 0;
        }
    }

    fn bytes(&mut self, b: &[u8]) -> Result<(), ShaderError> {
        for &x in b {
            self.emit(u64::from(x), 8)?;
        }
        Ok(())
    }

    fn enter(&mut self, id: u64, width: u32) -> Result<(), ShaderError> {
        self.emit(1, self.width())?; // ENTER_SUBBLOCK
        self.vbr(id, 8)?;
        self.vbr(u64::from(width), 4)?;
        self.align();
        self.words.push(0);
        self.stack.push((width, self.words.len()));
        Ok(())
    }

    fn exit(&mut self) -> Result<(), ShaderError> {
        self.emit(0, self.width())?; // END_BLOCK
        self.align();
        let (_, start) = self
            .stack
            .pop()
            .ok_or_else(|| ShaderError::internal("closing a block that was never opened"))?;
        let len = self
            .words
            .len()
            .checked_sub(start)
            .ok_or_else(|| ShaderError::internal("a block's length underflowed"))?;
        if start == 0 {
            return Err(ShaderError::internal("a block has no length word"));
        }
        self.words[start - 1] =
            u32::try_from(len).map_err(|_| ShaderError::internal("a block larger than 4 GiB"))?;
        Ok(())
    }

    /// An unabbreviated record.
    fn record(&mut self, code: u64, ops: &[u64]) -> Result<(), ShaderError> {
        self.emit(3, self.width())?;
        self.vbr(code, 6)?;
        self.vbr(
            u64::try_from(ops.len())
                .map_err(|_| ShaderError::internal("too many record operands"))?,
            6,
        )?;
        for &o in ops {
            self.vbr(o, 6)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Vec<u8> {
        self.align();
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tests in this module are reused from VIctory (github.com/fxceless/victory-fork,
    // GPL-3.0-or-later), crates/victory-shader/src/emit/bitcode.rs @ 4c60466140f4. Their
    // expected values are computed in the test itself or snapshotted from emax's writer; none
    // came from the console SDK's compiler.

    #[test]
    fn vbr_and_blocks() {
        // VIctory `bitcode.rs` @ 4c60466140f4; the expected chunks are hand-derived.
        let mut w = Writer::default();
        w.vbr(5, 6).expect("a VBR value");
        w.vbr(100, 6).expect("a VBR value"); // two chunks: 100 = 0b1100100 -> 0b100100 | 32, then 3
        assert_eq!(w.cur, 5 | (0b10_0100 << 6) | (3 << 12));
        let mut w = Writer::default();
        w.enter(8, 3).expect("a block");
        w.record(1, &[1]).expect("a record");
        w.exit().expect("the block to close");
        let bytes = w.finish();
        // header word, length word, one record word, end word.
        assert_eq!(bytes.len() % 4, 0);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 1);
        assert_eq!(signed(-3), 7);
        assert_eq!(signed(2), 4);
    }

    /// A structured shader's shape: `stages` if/else diamonds in a row, each merge with one
    /// phi per register (as the lowering makes them), then a loop, and a tail that reads only
    /// the first `read` registers.
    fn synthetic(regs: usize, stages: usize, read: usize) -> Module {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        let f = m.function("dx.op.synthetic", fty, Some(Attr::ReadNone), false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let mut b = m.new_block();
        let mut cur: Vec<V> = (0..regs).map(|r| m.i32(r as u32)).collect();
        for s in 0..stages {
            let c = m
                .cmp(b, pred::EQ, cur[0], cur[s % regs])
                .expect("a compare");
            let (t, e, j) = (m.new_block(), m.new_block(), m.new_block());
            m.terminate(b, Term::CondBr(c, t, e)).expect("a terminator");
            let x = m
                .call(t, f, vec![cur[s % regs], cur[(s + 1) % regs]])
                .expect("a call");
            m.terminate(t, Term::Br(j)).expect("a terminator");
            m.terminate(e, Term::Br(j)).expect("a terminator");
            cur = (0..regs)
                .map(|r| {
                    let p = m.phi(j, i32t).expect("a phi");
                    let tv = if r == s % regs { x } else { cur[r] };
                    m.set_phi(p, vec![(tv, t), (cur[r], e)])
                        .expect("phi inputs");
                    p
                })
                .collect();
            b = j;
        }
        // A loop: header phis fed back from an empty latch (which is folded).
        let (head, body, latch, exit) =
            (m.new_block(), m.new_block(), m.new_block(), m.new_block());
        m.terminate(b, Term::Br(head)).expect("a terminator");
        let phis: Vec<V> = (0..regs)
            .map(|_| m.phi(head, i32t).expect("a phi"))
            .collect();
        let one = m.i32(1);
        let stepped: Vec<V> = phis
            .iter()
            .map(|&p| m.bin(body, Bin::Add, p, one).expect("an add"))
            .collect();
        let c = m
            .cmp(body, pred::IULT, stepped[0], cur[0])
            .expect("a compare");
        m.terminate(head, Term::Br(body)).expect("a terminator");
        m.terminate(body, Term::CondBr(c, latch, exit))
            .expect("a terminator");
        m.terminate(latch, Term::Br(head)).expect("a terminator");
        for r in 0..regs {
            m.set_phi(phis[r], vec![(cur[r], b), (stepped[r], latch)])
                .expect("phi inputs");
        }
        let mut acc = stepped[0];
        for &v in &stepped[1..read.max(1)] {
            acc = m.bin(exit, Bin::Add, acc, v).expect("an add");
        }
        let _ = m.call(exit, f, vec![acc, cur[0]]).expect("a call");
        m.terminate(exit, Term::Ret).expect("a terminator");
        m
    }

    /// Liveness as `write` computed it before the worklist: whole passes over the
    /// instructions until one changes nothing.
    fn live_by_passes(m: &Module) -> Vec<bool> {
        let mut live = vec![false; m.insts.len()];
        for b in &m.blocks {
            for &i in &b.body {
                live[i as usize] = true;
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = b.term {
                live[c as usize] = true;
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for (i, inst) in m.insts.iter().enumerate() {
                if live[i] {
                    for_each_operand(&inst.op, |v| {
                        if let V::Inst(j) = v
                            && !live[j as usize]
                        {
                            live[j as usize] = true;
                            changed = true;
                        }
                    });
                }
            }
        }
        live
    }

    #[test]
    fn worklist_liveness_matches_passes() {
        // VIctory `bitcode.rs` @ 4c60466140f4; the expectation is the independent pass loop
        // below, not a captured value.
        for (regs, stages, read) in [(1, 0, 1), (1, 1, 1), (4, 3, 1), (8, 17, 3), (16, 40, 16)] {
            let m = synthetic(regs, stages, read);
            let live = m.live();
            assert_eq!(live, live_by_passes(&m), "{regs} regs x {stages} stages");
        }
    }

    #[test]
    fn unread_phis_are_dropped() {
        // VIctory `bitcode.rs` @ 4c60466140f4; the expectation is structural (which phis are
        // read), hand-derived in the test.
        let mut m = Module::default();
        let i32t = m.int(32);
        let (entry, join) = (m.new_block(), m.new_block());
        let (a, b) = (m.i32(1), m.i32(2));
        m.terminate(entry, Term::Br(join)).expect("a terminator");
        let read = m.phi(join, i32t).expect("a phi");
        let unread = m.phi(join, i32t).expect("a phi");
        // A cycle of phis that only feed each other stays dead.
        let cyc_a = m.phi(join, i32t).expect("a phi");
        let cyc_b = m.phi(join, i32t).expect("a phi");
        m.set_phi(read, vec![(a, entry)]).expect("phi inputs");
        m.set_phi(unread, vec![(b, entry)]).expect("phi inputs");
        m.set_phi(cyc_a, vec![(cyc_b, entry)]).expect("phi inputs");
        m.set_phi(cyc_b, vec![(cyc_a, entry)]).expect("phi inputs");
        let sum = m.bin(join, Bin::Add, read, b).expect("an add");
        m.terminate(join, Term::Ret).expect("a terminator");
        let ids = |v: V| match v {
            V::Inst(i) => i as usize,
            _ => unreachable!(),
        };
        let live = m.live();
        assert!(live[ids(read)] && live[ids(sum)]);
        assert!(!live[ids(unread)] && !live[ids(cyc_a)] && !live[ids(cyc_b)]);
        assert_eq!(live, live_by_passes(&m));
    }

    #[test]
    fn successors_of_each_terminator() {
        // VIctory `bitcode.rs` @ 4c60466140f4; the expected successors are hand-derived from
        // the terminator's shape.
        assert!(successors(None).is_empty());
        assert!(successors(Some(Term::Ret)).is_empty());
        assert_eq!(&*successors(Some(Term::Br(7))), &[7]);
        assert_eq!(&*successors(Some(Term::CondBr(V::Const(0), 3, 5))), &[3, 5]);
    }

    /// The bytes as hex, eight bytes (16 digits) per line: short enough that
    /// `cargo xtask policy` does not mistake a committed snapshot for key material.
    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut text = String::with_capacity(bytes.len() * 2 + bytes.len() / 8);
        for (i, chunk) in bytes.chunks(8).enumerate() {
            if i > 0 {
                text.push('\n');
            }
            for byte in chunk {
                let _ = write!(text, "{byte:02x}");
            }
        }
        text
    }

    /// The written bytes are pinned to the writer's output.
    #[test]
    fn written_bytes_unchanged_64x64() {
        // VIctory `bitcode.rs` @ 4c60466140f4; the value is our writer's own output, pinned
        // as a pending snapshot for review, never a console-compiler capture.
        let bytes = write_bitcode(&synthetic(64, 64, 64)).expect("the module writes");
        insta::assert_snapshot!(hex(&bytes));
    }

    /// The written bytes are pinned to the writer's output.
    #[test]
    fn written_bytes_unchanged_128x256() {
        // VIctory `bitcode.rs` @ 4c60466140f4; the value is our writer's own output, pinned
        // as a pending snapshot for review, never a console-compiler capture.
        let bytes = write_bitcode(&synthetic(128, 256, 32)).expect("the module writes");
        insta::assert_snapshot!(hex(&bytes));
    }

    /// A branch on a constant loses one side, so a join's phi loses one incoming edge. The
    /// optimiser folds the one-armed phi into the value the surviving arm supplies; the writer
    /// then lays the join out without naming the removed predecessor.
    #[test]
    fn a_removed_predecessor_is_folded_into_the_phi() {
        use crate::dxil::opt::{OptProfile, optimise};

        let mut m = Module::default();
        let void = m.void();
        let i32t = m.int(32);
        let fty = m.func_ty(i32t, vec![i32t]);
        let f = m.function("dx.op.synthetic", fty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t]);
        let sink = m.function("dx.op.synthetic.store", sink_ty, None, false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let (entry, then_block, else_block, join) =
            (m.new_block(), m.new_block(), m.new_block(), m.new_block());
        let (one, two, holds) = (m.i32(1), m.i32(2), m.bool(true));
        m.terminate(entry, Term::CondBr(holds, then_block, else_block))
            .expect("a terminator");
        let from_then = m.call(then_block, f, vec![one]).expect("a call");
        let from_else = m.call(else_block, f, vec![two]).expect("a call");
        m.terminate(then_block, Term::Br(join))
            .expect("a terminator");
        m.terminate(else_block, Term::Br(join))
            .expect("a terminator");
        let merged = m.phi(join, i32t).expect("a phi");
        m.set_phi(
            merged,
            vec![(from_then, then_block), (from_else, else_block)],
        )
        .expect("phi inputs");
        let sum = m.bin(join, Bin::Add, merged, one).expect("an add");
        m.call(join, sink, vec![sum]).expect("a sink call");
        m.terminate(join, Term::Ret).expect("a terminator");

        optimise(&mut m, OptProfile::Safe);

        assert!(
            matches!(m.blocks[entry].term, Some(Term::Br(t)) if t == then_block),
            "the constant branch goes one way"
        );
        assert!(
            m.blocks[join].phis.is_empty(),
            "the one-armed phi folds into its value"
        );
        let add = m.blocks[join]
            .body
            .iter()
            .copied()
            .find(|&i| matches!(m.insts[i as usize].op, Op::Bin(Bin::Add, ..)))
            .expect("the add survives through the sink");
        let Op::Bin(Bin::Add, left, _) = m.insts[add as usize].op else {
            panic!("the add");
        };
        assert_eq!(
            left, from_then,
            "the removed predecessor's value is gone, not written"
        );
        write_bitcode(&m).expect("the folded join writes");
    }

    /// A phi record names its incoming blocks by layout position. An edge from a block the
    /// writer does not lay out used to become `u64::MAX` -- a block index no module has. The
    /// writer refuses it as its own broken invariant instead.
    #[test]
    fn a_phi_edge_to_an_unwritten_block_is_an_error() {
        let mut m = Module::default();
        let void = m.void();
        let i32t = m.int(32);
        let sink_ty = m.func_ty(void, vec![i32t]);
        let sink = m.function("dx.op.synthetic.store", sink_ty, None, false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let (entry, join, orphan) = (m.new_block(), m.new_block(), m.new_block());
        let (one, two) = (m.i32(1), m.i32(2));
        m.terminate(entry, Term::Br(join)).expect("a terminator");
        // Nothing branches here: the writer does not lay it out.
        m.terminate(orphan, Term::Ret).expect("a terminator");
        let merged = m.phi(join, i32t).expect("a phi");
        m.set_phi(merged, vec![(one, entry), (two, orphan)])
            .expect("phi inputs");
        m.call(join, sink, vec![merged]).expect("a sink call");
        m.terminate(join, Term::Ret).expect("a terminator");

        let error = write_bitcode(&m).expect_err("an edge to an unwritten block is refused");
        assert_eq!(
            error,
            ShaderError::Internal {
                what: "a phi incoming from a block that is not written",
            }
        );
    }
}
