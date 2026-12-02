// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/shader.rs @ 4c60466140f4. Changes: the container scaffold reduced to the C3 straight-line compute subset, user data as root constants at b0 space 0, buffers through the resource descriptor heap, and the SFI0 flags written from emax's `usage` scan.

//! The compute lowering: C3's straight-line programs and C4's multi-block control flow, to DXIL.
//!
//! A program is decoded, put in SSA ([`crate::ir`]) and lowered one instruction at a time. The
//! subset is exact: the scalar and vector ALU instructions of a straight-line compute shader,
//! dword loads and stores through the resource descriptor heap, `s_waitcnt` (dropped as a
//! scheduling hint) and `s_endpgm` (the end of the module). Anything else is refused with
//! [`ShaderError::Unsupported`] at the instruction that needs it; nothing is emitted.
//!
//! Multi-block programs are lowered by the `control_flow` pass. Any reducible CFG whose
//! conditional exits are `s_cbranch_scc0`/`s_cbranch_scc1` on an `s_cmp_eq_u32` in the same
//! block, with no mask or system register access, goes through the generic uniform path: its
//! P1–P12 proof is in `control_flow/uniform.rs` and the rule table is
//! `docs/superpowers/specs/2026-12-02-phase1-c4-structurizer-design.md`. The canonical EXEC
//! `if/else` (a saved mask, a per-lane `v_cmpx_eq_u32`, `s_cbranch_execz`, a complementary mask
//! at the transition and a restore at the join) keeps its own proof. Every other multi-block
//! program is refused at the instruction that breaks the applicable form.
//!
//! Binding (spec decision 3): user SGPRs `s0..s{n-1}` arrive as root constants, a CBV at `b0`
//! in space 0. A 64-bit global address splits into window = high 32 bits and offset = low
//! 32 bits (ADR 0003); the window indexes the resource descriptor heap, where the host binds a
//! raw `RWByteAddressBuffer` for every window (a UAV can be read as well as written). Every
//! heap handle is annotated as a raw UAV, so a load and a store on the same window use one
//! descriptor.
//!
//! `wave64` is carried into the IR (it decides how many dwords EXEC has) but C3's subset is
//! lane-independent: no EXEC mask is consulted and no `[WaveSize]` attribute is emitted. WARP
//! refuses `[WaveSize(64)]` (ADR 0004); wave-size-dependent lowering is C6.

mod control_flow;
mod memory;
mod salu;
mod valu;

use std::collections::HashMap;

use crate::dxil::bitcode::{Bin, Cast, Md, Module, Op, Term, Ty, V};
use crate::dxil::census::instruction_count;
use crate::dxil::container::{self, Binding, ContainerMeta};
use crate::dxil::opt::{OptProfile, Usage, optimise, usage};
use crate::dxil::write_bitcode;
use crate::error::ShaderError;
use crate::ir::{self, Exit, Reg};
use crate::isa::Operand;

/// What the caller knows about a compute program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputeInterface {
    /// The console's wave width. Carried into the IR; no wave-size-dependent code is emitted
    /// in C3.
    pub wave64: bool,
    /// VGPRs `v0..v{n-1}` the program may use.
    pub vgprs: u16,
    /// User SGPRs `s0..s{n-1}`, delivered as root constants.
    pub user_sgprs: u8,
    /// The thread-group size.
    pub threads: [u32; 3],
}

/// A translated program: the finished DXIL container and the optimised instruction count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translated {
    pub dxil: Vec<u8>,
    pub instruction_count: usize,
}

/// Translates one compute program to a DXIL container.
///
/// The subset is exact for the instructions that must lower: anything else that reaches the
/// lowering is [`ShaderError::Unsupported`]. The IR removes data-free scheduling hints before
/// the lowering (`s_waitcnt`, `s_nop`, `s_clause`, `s_inst_prefetch`, `s_sleep`,
/// `s_ttracedata`, `v_nop`, ...), so a program containing them is accepted and they produce no
/// DXIL. A single block must end in `s_endpgm`. Every other multi-block program is lowered by
/// the `control_flow` pass: the generic uniform path accepts any reducible CFG whose conditional
/// exits are `s_cbranch_scc0`/`s_cbranch_scc1` on an `s_cmp_eq_u32` in the same block (proof
/// rules P1–P12 in `docs/superpowers/specs/2026-12-02-phase1-c4-structurizer-design.md`), and
/// the canonical EXEC `if/else` keeps its own proof; anything outside them is refused at the
/// instruction that leaves the form.
pub fn translate_compute(
    code: &[u32],
    iface: &ComputeInterface,
) -> Result<Translated, ShaderError> {
    let program = crate::isa::decode_program(code)?;
    let function = ir::build(&program, iface.wave64, iface.vgprs)?;
    let built = build(&function, iface)?;
    let bitcode = write_bitcode(&built.module)?;
    let meta = ContainerMeta {
        stage: 5,
        features: built.features,
        flag: false,
        inputs: &[],
        outputs: &[],
        prims: &[],
        mesh: None,
        geometry: None,
        bindings: &built.bindings,
        threads: iface.threads,
        wave_size: None,
    };
    let dxil = container::container(&bitcode, &meta)?;
    Ok(Translated {
        dxil,
        instruction_count: built.instruction_count,
    })
}

/// A finished, optimised module and what the container says about it.
pub(crate) struct Built {
    pub(crate) module: Module,
    pub(crate) bindings: Vec<Binding>,
    pub(crate) features: u64,
    pub(crate) instruction_count: usize,
}

/// Lowers an IR function, cleans it up and adds the entry-point metadata.
pub(crate) fn build(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Built, ShaderError> {
    if let Some(built) = control_flow::try_build(function, iface)? {
        return Ok(built);
    }
    straight_line(function)?;
    if function.blocks.is_empty() {
        return Err(ShaderError::internal("a function without a block"));
    }
    let mut lowerer = Lowerer::new(iface);
    lowerer.inputs = function
        .inputs
        .iter()
        .map(|&(reg, value)| (value, reg))
        .collect();
    for inst in &function.blocks[0].insts {
        lowerer.lower_inst(inst)?;
    }
    lowerer.finish()
}

/// C3 handles one block of straight-line code ending at `s_endpgm`.
fn straight_line(function: &ir::Function) -> Result<(), ShaderError> {
    for block in &function.blocks {
        if !block.phis.is_empty() {
            return Err(ShaderError::Malformed {
                pc: block.pc,
                what: "a phi in a straight-line program",
            });
        }
        if !matches!(block.exit, Exit::End) {
            let Some(inst) = block.insts.last() else {
                return Err(ShaderError::Malformed {
                    pc: block.pc,
                    what: "a block without instructions",
                });
            };
            return Err(ShaderError::Unsupported {
                pc: inst.pc,
                mnemonic: inst.name(),
            });
        }
    }
    if function.blocks.len() > 1 {
        return Err(ShaderError::Malformed {
            pc: function.blocks[1].pc,
            what: "more than one block in a straight-line program",
        });
    }
    Ok(())
}

/// The `SFI0` feature bits of what a module uses (the validator's feature table).
pub(crate) fn features(used: &Usage) -> u64 {
    let mut bits = 0u64;
    if used.wave_ops {
        bits |= 0x4000;
    }
    if used.int64 {
        bits |= 0x8000;
    }
    if used.typed_uav_loads {
        bits |= 0x800;
    }
    if used.heap_views {
        bits |= 0x200_0000;
    }
    if used.heap_samplers {
        bits |= 0x400_0000;
    }
    if used.atomic64 {
        bits |= 0x40_0000 | 0x1000_0000;
    }
    bits
}

/// The entry point's shader-flag metadata (property tag 0), which the validator compares with
/// the module's instructions. C3 has no atomics, so the three 64-bit atomic flags are never
/// declared.
pub(crate) fn shader_flags(used: &Usage) -> u64 {
    let mut flags = 0u64;
    if used.typed_uav_loads {
        flags |= 1 << 13;
    }
    if used.wave_ops {
        flags |= 1 << 19;
    }
    if used.int64 {
        flags |= 1 << 20;
    }
    if used.heap_views {
        flags |= 1 << 30;
    }
    if used.heap_samplers {
        flags |= 1 << 31;
    }
    flags
}

/// A value and the DXIL type it is carried as.
#[derive(Clone, Copy)]
pub(crate) struct Typed {
    pub(crate) v: V,
    pub(crate) kind: Kind,
}

/// The two DXIL value types the C3 subset uses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    I32,
    F32,
}

/// State while one function is lowered.
pub(crate) struct Lowerer {
    pub(crate) m: Module,
    pub(crate) types: Types,
    pub(crate) block: usize,
    pub(crate) values: HashMap<ir::Value, Typed>,
    pub(crate) inputs: HashMap<ir::Value, Reg>,
    pub(crate) user_sgprs: u8,
    pub(crate) user_handle: Option<V>,
    pub(crate) user_dwords: u32,
    pub(crate) main: V,
    threads: [u32; 3],
}

/// The named types the scaffold needs.
pub(crate) struct Types {
    pub(crate) void: Ty,
    pub(crate) i32: Ty,
    pub(crate) f32: Ty,
    pub(crate) handle: Ty,
    pub(crate) props: Ty,
    pub(crate) bind: Ty,
    pub(crate) cbuf_ret: Ty,
    pub(crate) res_ret: Ty,
}

impl Lowerer {
    pub(super) fn new(iface: &ComputeInterface) -> Self {
        let mut m = Module::default();
        let void = m.void();
        let i8 = m.int(8);
        let i32 = m.int(32);
        let f32 = m.float();
        let i8p = m.ptr(i8);
        let handle = m.named_struct("dx.types.Handle", vec![i8p]);
        let props = m.named_struct("dx.types.ResourceProperties", vec![i32, i32]);
        let bind = m.named_struct("dx.types.ResBind", vec![i32, i32, i32, i8]);
        let cbuf_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32, i32, i32, i32]);
        let res_ret = m.named_struct("dx.types.ResRet.i32", vec![i32, i32, i32, i32, i32]);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        let main = m.function("main", main_ty, None, true);
        let block = m.new_block();
        Self {
            m,
            types: Types {
                void,
                i32,
                f32,
                handle,
                props,
                bind,
                cbuf_ret,
                res_ret,
            },
            block,
            values: HashMap::new(),
            inputs: HashMap::new(),
            user_sgprs: iface.user_sgprs,
            user_handle: None,
            user_dwords: 0,
            main,
            threads: iface.threads,
        }
    }

    /// A `dx.op.<name>` call with `opcode` first and `args` after, in the current block.
    pub(crate) fn op(
        &mut self,
        name: &str,
        attr: crate::dxil::bitcode::Attr,
        ret: Ty,
        opcode: u32,
        args: &[V],
    ) -> Result<V, ShaderError> {
        let mut params = vec![self.types.i32];
        for &arg in args {
            params.push(self.m.type_of(arg)?);
        }
        let fty = self.m.func_ty(ret, params);
        self.m.ptr(fty);
        let f = self
            .m
            .function(&format!("dx.op.{name}"), fty, Some(attr), false);
        let mut all = vec![self.m.i32(opcode)];
        all.extend_from_slice(args);
        let block = self.block;
        self.m.call(block, f, all)
    }

    /// `v` read as `kind`, bitcast when the producer carried the other type.
    pub(crate) fn fetch(
        &mut self,
        inst: &ir::Inst,
        value: ir::Value,
        kind: Kind,
    ) -> Result<V, ShaderError> {
        let typed = self.value(inst, value)?;
        self.as_kind(typed, kind)
    }

    /// A typed value as `kind`, bitcast when it carries the other type.
    pub(crate) fn as_kind(&mut self, typed: Typed, kind: Kind) -> Result<V, ShaderError> {
        if typed.kind == kind {
            return Ok(typed.v);
        }
        let to = match kind {
            Kind::I32 => self.types.i32,
            Kind::F32 => self.types.f32,
        };
        let block = self.block;
        self.m.cast(block, Cast::Bitcast, typed.v, to)
    }

    /// An operand's value and the type it is carried as.
    pub(crate) fn typed(
        &mut self,
        inst: &ir::Inst,
        operand: Operand,
    ) -> Result<Typed, ShaderError> {
        let typed = match operand {
            Operand::Sgpr(code) => match self.read(inst, Reg::S(code)) {
                Some(value) => self.value(inst, value)?,
                None => return Err(unsupported(inst)),
            },
            Operand::Vgpr(code) => match self.read(inst, Reg::V(code)) {
                Some(value) => self.value(inst, value)?,
                None => return Err(unsupported(inst)),
            },
            Operand::Null => Typed {
                v: self.m.i32(0),
                kind: Kind::I32,
            },
            Operand::Inline(value) => Typed {
                v: self.m.i32(value as u32),
                kind: Kind::I32,
            },
            Operand::InlineF32(value) => Typed {
                v: self.m.f32(value.to_bits()),
                kind: Kind::F32,
            },
            Operand::Literal(value) => Typed {
                v: self.m.i32(value),
                kind: Kind::I32,
            },
            _ => return Err(unsupported(inst)),
        };
        Ok(typed)
    }

    /// An operand read as `kind`.
    pub(crate) fn operand(
        &mut self,
        inst: &ir::Inst,
        operand: Operand,
        kind: Kind,
    ) -> Result<V, ShaderError> {
        let typed = self.typed(inst, operand)?;
        self.as_kind(typed, kind)
    }

    /// One binary operation in the current block.
    pub(crate) fn bin(&mut self, op: Bin, a: V, b: V) -> Result<V, ShaderError> {
        let block = self.block;
        self.m.bin(block, op, a, b)
    }

    /// An operand field's raw value.
    pub(crate) fn field(&self, inst: &ir::Inst, name: &str) -> Result<u32, ShaderError> {
        field(inst, name)
    }

    /// Lowers one instruction of the C3 subset.
    pub(super) fn lower_inst(&mut self, inst: &ir::Inst) -> Result<(), ShaderError> {
        let name = inst.name();
        match name {
            "global_load_dword" | "global_store_dword" => memory::lower(self, inst),
            // The IR drops `s_waitcnt`; kept here in case that list changes.
            "s_waitcnt" => Ok(()),
            "s_endpgm" => Ok(()),
            name if is_scalar_alu(name) => salu::lower(self, inst),
            name if is_vector_alu(name) => valu::lower(self, inst),
            mnemonic => Err(ShaderError::Unsupported {
                pc: inst.pc,
                mnemonic,
            }),
        }
    }

    /// The value of `value`, loading an unmodified user SGPR from the root constants.
    pub(super) fn value(
        &mut self,
        inst: &ir::Inst,
        value: ir::Value,
    ) -> Result<Typed, ShaderError> {
        if let Some(&typed) = self.values.get(&value) {
            return Ok(typed);
        }
        let input = self.inputs.get(&value).copied();
        match input {
            Some(Reg::S(code)) if code < self.user_sgprs => {
                let v = self.user_dword(code)?;
                let typed = Typed { v, kind: Kind::I32 };
                self.values.insert(value, typed);
                Ok(typed)
            }
            _ => Err(ShaderError::Unsupported {
                pc: inst.pc,
                mnemonic: inst.name(),
            }),
        }
    }

    /// User SGPR `index` as a root constant: dword `index` of the CBV at `b0` space 0.
    pub(super) fn user_dword(&mut self, index: u8) -> Result<V, ShaderError> {
        let handle = self.user_data_handle()?;
        let row = self.m.i32(u32::from(index) / 4);
        let r = self.op(
            "cbufferLoadLegacy.i32",
            crate::dxil::bitcode::Attr::ReadOnly,
            self.types.cbuf_ret,
            59,
            &[handle, row],
        )?;
        self.user_dwords = self.user_dwords.max(u32::from(index) + 1);
        let block = self.block;
        self.m.extract(block, r, u32::from(index) % 4)
    }

    /// The root-constants handle: a CBV at `b0` space 0, sized by `user_sgprs` dwords.
    fn user_data_handle(&mut self) -> Result<V, ShaderError> {
        if let Some(h) = self.user_handle {
            return Ok(h);
        }
        let zero = self.m.i32(0);
        let space = self.m.i32(0);
        let class = self.m.i8(2);
        let bind = self
            .m
            .aggregate(self.types.bind, &[zero, zero, space, class])?;
        let no = self.m.bool(false);
        let h = self.op(
            "createHandleFromBinding",
            crate::dxil::bitcode::Attr::ReadNone,
            self.types.handle,
            217,
            &[bind, zero, no],
        )?;
        let h = self.annotate(h, 13, self.user_size())?;
        self.user_handle = Some(h);
        Ok(h)
    }

    /// The root constants' size in bytes, rounded to a 16-byte cbuffer row.
    fn user_size(&self) -> u32 {
        u32::from(self.user_sgprs).next_multiple_of(4) * 4
    }

    /// Annotates a handle with the two resource-property dwords.
    pub(crate) fn annotate(&mut self, h: V, kind: u32, second: u32) -> Result<V, ShaderError> {
        let first = self.m.i32(kind);
        let second = self.m.i32(second);
        let props = self.m.aggregate(self.types.props, &[first, second])?;
        self.op(
            "annotateHandle",
            crate::dxil::bitcode::Attr::ReadNone,
            self.types.handle,
            216,
            &[h, props],
        )
    }

    /// Records the value an instruction leaves in `reg`.
    pub(crate) fn define(
        &mut self,
        inst: &ir::Inst,
        reg: Reg,
        value: V,
        kind: Kind,
    ) -> Result<(), ShaderError> {
        if reg == Reg::Scc {
            return Ok(());
        }
        match inst.writes.iter().find(|(r, _)| *r == reg) {
            Some(&(_, v)) => {
                self.values.insert(v, Typed { v: value, kind });
                Ok(())
            }
            None => Err(ShaderError::Malformed {
                pc: inst.pc,
                what: "a lowered write the instruction does not make",
            }),
        }
    }

    /// The SSA value an operand register holds at this instruction.
    pub(crate) fn read(&self, inst: &ir::Inst, reg: Reg) -> Option<ir::Value> {
        inst.reads.iter().find(|(r, _)| *r == reg).map(|&(_, v)| v)
    }

    pub(super) fn finish(mut self) -> Result<Built, ShaderError> {
        let block = self.block;
        self.m.terminate(block, Term::Ret)?;
        optimise(&mut self.m, OptProfile::Safe);
        let used = usage(&self.m);
        let features = features(&used);
        let (bindings, resources) = self.resources()?;
        self.entry_points(resources, &used)?;
        let count = instruction_count(&self.m);
        Ok(Built {
            module: self.m,
            bindings,
            features,
            instruction_count: count,
        })
    }

    /// The `dx.resources` metadata and the PSV0 bindings, when the optimised code still reads
    /// the root constants.
    fn resources(&mut self) -> Result<(Vec<Binding>, Option<Md>), ShaderError> {
        if !self.uses_user_data() {
            return Ok((Vec::new(), None));
        }
        let dwords = self
            .user_dwords
            .max(u32::from(self.user_sgprs))
            .next_multiple_of(4);
        let arr = self.m.array(dwords, self.types.i32);
        let ty = self.m.named_struct("UserData", vec![arr]);
        let p = self.m.ptr(ty);
        let undef = self.m.undef(p);
        let var = self.m.md_value(undef)?;
        let empty = self.m.md_str("");
        let zero = self.int_md(0)?;
        let space = self.int_md(0)?;
        let register = self.int_md(0)?;
        let range = self.int_md(1)?;
        let size = self.int_md(dwords * 4)?;
        let record = self.m.md_node(vec![
            Some(zero),
            Some(var),
            Some(empty),
            Some(space),
            Some(register),
            Some(range),
            Some(size),
            None,
        ]);
        let list = self.m.md_node(vec![Some(record)]);
        let resources = self.m.md_node(vec![None, None, Some(list), None]);
        self.m.named_md("dx.resources", vec![resources]);
        Ok((
            vec![Binding {
                kind: 2,
                space: 0,
                register: 0,
                dxil_kind: 13,
            }],
            Some(resources),
        ))
    }

    fn uses_user_data(&self) -> bool {
        let reached = self.m.reached();
        self.m.blocks.iter().zip(reached).any(|(block, reached)| {
            reached
                && block
                    .phis
                    .iter()
                    .chain(&block.body)
                    .any(|&i| is_call(&self.m, i, "dx.op.cbufferLoadLegacy.i32"))
        })
    }

    /// `dx.entryPoints`, `dx.version`, `dx.valver`, `dx.shaderModel` and `llvm.ident`.
    fn entry_points(&mut self, resources: Option<Md>, used: &Usage) -> Result<(), ShaderError> {
        let main = self.m.md_value(self.main)?;
        let name = self.m.md_str("main");
        let props = self.entry_properties(used)?;
        let entry = self
            .m
            .md_node(vec![Some(main), Some(name), None, resources, props]);
        let ident = self.m.md_str("emax");
        let ident = self.m.md_node(vec![Some(ident)]);
        self.m.named_md("llvm.ident", vec![ident]);
        let one = self.int_md(1)?;
        let six = self.int_md(6)?;
        let version = self.m.md_node(vec![Some(one), Some(six)]);
        self.m.named_md("dx.version", vec![version]);
        self.m.named_md("dx.valver", vec![version]);
        let cs = self.m.md_str("cs");
        let sm = self.m.md_node(vec![Some(cs), Some(six), Some(six)]);
        self.m.named_md("dx.shaderModel", vec![sm]);
        self.m.named_md("dx.entryPoints", vec![entry]);
        Ok(())
    }

    fn entry_properties(&mut self, used: &Usage) -> Result<Option<Md>, ShaderError> {
        let mut props = Vec::new();
        let flags = shader_flags(used);
        if flags != 0 {
            let tag = self.int_md(0)?;
            let i64t = self.m.int(64);
            let value = self.m.int_const(i64t, flags as i64);
            let value = self.m.md_value(value)?;
            props.push(Some(tag));
            props.push(Some(value));
        }
        let tag = self.int_md(4)?;
        let a = self.int_md(self.threads[0])?;
        let b = self.int_md(self.threads[1])?;
        let c = self.int_md(self.threads[2])?;
        let threads = self.m.md_node(vec![Some(a), Some(b), Some(c)]);
        props.push(Some(tag));
        props.push(Some(threads));
        Ok(Some(self.m.md_node(props)))
    }

    fn int_md(&mut self, value: u32) -> Result<Md, ShaderError> {
        let c = self.m.i32(value);
        self.m.md_value(c)
    }
}

/// An operand field's raw value.
pub(crate) fn field(inst: &ir::Inst, name: &str) -> Result<u32, ShaderError> {
    inst.instr.fields.get(name).ok_or(ShaderError::Malformed {
        pc: inst.pc,
        what: "an operand field its encoding does not declare",
    })
}

/// The refusal for an instruction the C3 lowering does not handle.
pub(crate) fn unsupported(inst: &ir::Inst) -> ShaderError {
    ShaderError::Unsupported {
        pc: inst.pc,
        mnemonic: inst.name(),
    }
}

/// The scalar ALU instructions of the C3 subset.
pub(super) const SCALAR_ALU: &[&str] = &[
    "s_mov_b32",
    "s_add_u32",
    "s_sub_u32",
    "s_and_b32",
    "s_or_b32",
    "s_xor_b32",
    "s_lshl_b32",
    "s_lshr_b32",
    "s_mul_i32",
];

/// The vector ALU instructions of the C3 subset.
pub(super) const VECTOR_ALU: &[&str] = &[
    "v_mov_b32",
    "v_add_nc_u32",
    "v_sub_nc_u32",
    "v_and_b32",
    "v_or_b32",
    "v_xor_b32",
    "v_lshlrev_b32",
    "v_lshrrev_b32",
    "v_mul_lo_u32",
    "v_add_f32",
    "v_sub_f32",
    "v_mul_f32",
    "v_fma_f32",
    "v_cvt_f32_u32",
    "v_cvt_u32_f32",
];

/// Whether `name` is one of the scalar ALU instructions C3 lowers.
pub(super) fn is_scalar_alu(name: &str) -> bool {
    SCALAR_ALU.contains(&name)
}

/// Whether `name` is one of the vector ALU instructions C3 lowers.
pub(super) fn is_vector_alu(name: &str) -> bool {
    VECTOR_ALU.contains(&name)
}

fn is_call(m: &Module, i: u32, name: &str) -> bool {
    match m.insts.get(i as usize).map(|inst| &inst.op) {
        Some(Op::Call(f, _)) => m
            .funcs
            .get(*f as usize)
            .is_some_and(|func| func.name == name),
        _ => false,
    }
}

/// The subset, for the test cases and the report. Every entry has an arm in
/// [`Lowerer::lower_inst`], except `s_waitcnt`, which the IR drops before the lowering.
#[cfg(test)]
fn subset() -> Vec<&'static str> {
    let mut names = SCALAR_ALU.to_vec();
    names.extend(VECTOR_ALU);
    names.extend([
        "global_load_dword",
        "global_store_dword",
        "s_waitcnt",
        "s_endpgm",
    ]);
    names
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{Built, ComputeInterface, build};
    use crate::dxil::bitcode::{Const, Module, Op, V};
    use crate::generated::{Encoding, Opcode};
    use crate::ir;
    use crate::isa::{Instr, encode};

    pub(crate) fn with(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
        let mut instr = Instr::canonical(opcode);
        for (name, value) in fields {
            assert!(instr.fields.set(name, *value), "no field {name}");
        }
        instr
    }

    /// `s_mov_b32 dst, <32-bit literal>`.
    pub(crate) fn literal_s_mov(dst: u8, value: u32) -> Instr {
        let mut instr = Instr::new(Opcode::SMovB32, Encoding::Sop1InstLiteral);
        assert!(instr.fields.set("SDST", u32::from(dst)));
        assert!(instr.fields.set_literal(value));
        instr
    }

    pub(crate) fn mov_s(dst: u8, src: u32) -> Instr {
        with(Opcode::SMovB32, &[("SDST", u32::from(dst)), ("SSRC0", src)])
    }

    pub(crate) fn mov_v(dst: u8, src: u32) -> Instr {
        with(Opcode::VMovB32, &[("VDST", u32::from(dst)), ("SRC0", src)])
    }

    pub(crate) fn sop2(opcode: Opcode, dst: u8, a: u32, b: u32) -> Instr {
        with(
            opcode,
            &[("SDST", u32::from(dst)), ("SSRC0", a), ("SSRC1", b)],
        )
    }

    pub(crate) fn vop1(opcode: Opcode, dst: u8, src: u32) -> Instr {
        with(opcode, &[("VDST", u32::from(dst)), ("SRC0", src)])
    }

    pub(crate) fn vop2(opcode: Opcode, dst: u8, src0: u32, src1: u8) -> Instr {
        with(
            opcode,
            &[
                ("VDST", u32::from(dst)),
                ("SRC0", src0),
                ("VSRC1", u32::from(src1)),
            ],
        )
    }

    pub(crate) fn vop3(opcode: Opcode, dst: u8, a: u32, b: u32, c: u32) -> Instr {
        with(
            opcode,
            &[
                ("VDST", u32::from(dst)),
                ("SRC0", a),
                ("SRC1", b),
                ("SRC2", c),
            ],
        )
    }

    pub(crate) fn global(opcode: Opcode, addr: u8, dst_or_data: u8) -> Instr {
        let field = if opcode == Opcode::GlobalLoadDword {
            "VDST"
        } else {
            "DATA"
        };
        with(
            opcode,
            &[
                ("ADDR", u32::from(addr)),
                (field, u32::from(dst_or_data)),
                ("SADDR", 125),
                ("OFFSET", 0),
            ],
        )
    }

    pub(crate) fn program(instrs: &[Instr]) -> Vec<u32> {
        instrs.iter().flat_map(encode).collect()
    }

    pub(crate) fn function(instrs: &[Instr], iface: &ComputeInterface) -> ir::Function {
        let code = program(instrs);
        let decoded = crate::isa::decode_program(&code)
            .unwrap_or_else(|error| panic!("the program decodes: {error}"));
        ir::build(&decoded, iface.wave64, iface.vgprs)
            .unwrap_or_else(|error| panic!("the program builds: {error}"))
    }

    pub(crate) fn translated(instrs: &[Instr], iface: &ComputeInterface) -> super::Translated {
        let code = program(instrs);
        super::translate_compute(&code, iface)
            .unwrap_or_else(|error| panic!("the program translates: {error}"))
    }

    pub(crate) fn built(instrs: &[Instr], iface: &ComputeInterface) -> Built {
        let f = function(instrs, iface);
        build(&f, iface).unwrap_or_else(|error| panic!("the program lowers: {error}"))
    }

    pub(crate) fn iface() -> ComputeInterface {
        ComputeInterface {
            wave64: false,
            vgprs: 8,
            user_sgprs: 4,
            threads: [1, 1, 1],
        }
    }

    /// Every `dx.op.<name>` call's arguments, in block order.
    pub(crate) fn calls(m: &Module, name: &str) -> Vec<Vec<V>> {
        let mut found = Vec::new();
        for block in &m.blocks {
            for &i in block.phis.iter().chain(&block.body) {
                if let Some(Op::Call(f, args)) = m.insts.get(i as usize).map(|inst| &inst.op)
                    && m.funcs
                        .get(*f as usize)
                        .is_some_and(|func| func.name == name)
                {
                    found.push(args.clone());
                }
            }
        }
        found
    }

    pub(crate) fn i32_of(m: &Module, v: V) -> Option<i32> {
        m.int_value(v).map(|x| x as i32)
    }

    pub(crate) fn f32_bits(m: &Module, v: V) -> Option<u32> {
        match v {
            V::Const(i) => match m.consts.get(i as usize).map(|c| &c.1) {
                Some(Const::Float(bits)) => Some(*bits),
                _ => None,
            },
            _ => None,
        }
    }

    /// The CBV size field of the `dx.resources` record, if there is one.
    pub(crate) fn resource_size(m: &Module) -> Option<i64> {
        use crate::dxil::bitcode::MdDef;
        let (_, nodes) = m.named.iter().find(|(name, _)| name == "dx.resources")?;
        let resources = *nodes.first()?;
        let MdDef::Node(lists) = m.mds.get(resources.0 as usize)? else {
            return None;
        };
        let cbvs = (*lists.get(2)?)?;
        let MdDef::Node(records) = m.mds.get(cbvs.0 as usize)? else {
            return None;
        };
        let record = (*records.first()?)?;
        let MdDef::Node(fields) = m.mds.get(record.0 as usize)? else {
            return None;
        };
        let size = (*fields.get(6)?)?;
        let MdDef::Value(_, V::Const(i)) = m.mds.get(size.0 as usize)? else {
            return None;
        };
        match m.consts.get(*i as usize).map(|c| &c.1) {
            Some(Const::Int(value)) => Some(*value),
            _ => None,
        }
    }

    /// The (kind, second) property words of every `annotateHandle` call.
    pub(crate) fn annotate_props(m: &Module) -> Vec<(i32, i32)> {
        calls(m, "dx.op.annotateHandle")
            .iter()
            .filter_map(|args| {
                let V::Const(i) = *args.get(2)? else {
                    return None;
                };
                let Const::Aggregate(fields) = &m.consts.get(i as usize)?.1 else {
                    return None;
                };
                let word = |slot: usize| match m.consts.get(*fields.get(slot)? as usize)?.1 {
                    Const::Int(value) => Some(value as i32),
                    _ => None,
                };
                Some((word(0)?, word(1)?))
            })
            .collect()
    }

    fn call_args<'a>(m: &'a Module, value: V, name: &str) -> Option<&'a Vec<V>> {
        let V::Inst(index) = value else {
            return None;
        };
        match &m.insts.get(index as usize)?.op {
            Op::Call(f, args) if m.funcs[*f as usize].name == name => Some(args),
            _ => None,
        }
    }

    /// The heap index a raw-buffer handle was made from: `annotateHandle` →
    /// `createHandleFromHeap` → the index argument.
    pub(crate) fn heap_index(m: &Module, handle: V) -> Option<u32> {
        let raw = *call_args(m, handle, "dx.op.annotateHandle")?.get(1)?;
        let args = call_args(m, raw, "dx.op.createHandleFromHeap")?;
        i32_of(m, *args.get(1)?).map(|x| x as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::generated::Opcode;
    use crate::isa::Instr;

    fn end() -> Instr {
        Instr::canonical(Opcode::SEndpgm)
    }

    /// One encoder-built program per subset instruction, with its sources defined.
    fn case(name: &str) -> Vec<Instr> {
        let mut body: Vec<Instr> = match name {
            "s_mov_b32" => vec![mov_s(0, 130)],
            "s_add_u32" => vec![mov_s(0, 128), mov_s(1, 129), sop2(Opcode::SAddU32, 2, 0, 1)],
            "s_sub_u32" => vec![mov_s(0, 130), mov_s(1, 129), sop2(Opcode::SSubU32, 2, 0, 1)],
            "s_and_b32" => vec![mov_s(0, 130), mov_s(1, 131), sop2(Opcode::SAndB32, 2, 0, 1)],
            "s_or_b32" => vec![mov_s(0, 130), mov_s(1, 131), sop2(Opcode::SOrB32, 2, 0, 1)],
            "s_xor_b32" => vec![mov_s(0, 130), mov_s(1, 131), sop2(Opcode::SXorB32, 2, 0, 1)],
            "s_lshl_b32" => vec![
                mov_s(0, 130),
                mov_s(1, 129),
                sop2(Opcode::SLshlB32, 2, 0, 1),
            ],
            "s_lshr_b32" => vec![
                mov_s(0, 130),
                mov_s(1, 129),
                sop2(Opcode::SLshrB32, 2, 0, 1),
            ],
            "s_mul_i32" => vec![mov_s(0, 130), mov_s(1, 131), sop2(Opcode::SMulI32, 2, 0, 1)],
            "v_mov_b32" => vec![mov_v(0, 240)],
            "v_add_nc_u32" => vec![
                mov_v(0, 130),
                mov_v(1, 131),
                vop2(Opcode::VAddNcU32, 2, 256, 1),
            ],
            "v_sub_nc_u32" => vec![
                mov_v(0, 130),
                mov_v(1, 131),
                vop2(Opcode::VSubNcU32, 2, 256, 1),
            ],
            "v_and_b32" => vec![
                mov_v(0, 130),
                mov_v(1, 131),
                vop2(Opcode::VAndB32, 2, 256, 1),
            ],
            "v_or_b32" => vec![
                mov_v(0, 130),
                mov_v(1, 131),
                vop2(Opcode::VOrB32, 2, 256, 1),
            ],
            "v_xor_b32" => vec![
                mov_v(0, 130),
                mov_v(1, 131),
                vop2(Opcode::VXorB32, 2, 256, 1),
            ],
            "v_lshlrev_b32" => vec![
                mov_v(0, 129),
                mov_v(1, 130),
                vop2(Opcode::VLshlrevB32, 2, 256, 1),
            ],
            "v_lshrrev_b32" => vec![
                mov_v(0, 129),
                mov_v(1, 130),
                vop2(Opcode::VLshrrevB32, 2, 256, 1),
            ],
            "v_mul_lo_u32" => vec![
                mov_v(0, 130),
                mov_v(1, 131),
                vop3(Opcode::VMulLoU32, 2, 256, 257, 0),
            ],
            "v_add_f32" => vec![
                mov_v(0, 240),
                mov_v(1, 242),
                vop2(Opcode::VAddF32, 2, 256, 1),
            ],
            "v_sub_f32" => vec![
                mov_v(0, 240),
                mov_v(1, 242),
                vop2(Opcode::VSubF32, 2, 256, 1),
            ],
            "v_mul_f32" => vec![
                mov_v(0, 240),
                mov_v(1, 242),
                vop2(Opcode::VMulF32, 2, 256, 1),
            ],
            "v_fma_f32" => vec![
                mov_v(0, 240),
                mov_v(1, 242),
                mov_v(2, 244),
                vop3(Opcode::VFmaF32, 3, 256, 257, 258),
            ],
            "v_cvt_f32_u32" => vec![mov_v(0, 129), vop1(Opcode::VCvtF32U32, 1, 256)],
            "v_cvt_u32_f32" => vec![mov_v(0, 240), vop1(Opcode::VCvtU32F32, 1, 256)],
            "global_load_dword" => vec![
                mov_v(2, 128),
                mov_v(3, 130),
                global(Opcode::GlobalLoadDword, 2, 4),
            ],
            "global_store_dword" => vec![
                mov_v(2, 128),
                mov_v(3, 130),
                mov_v(4, 131),
                global(Opcode::GlobalStoreDword, 2, 4),
            ],
            "s_waitcnt" => vec![with(Opcode::SWaitcnt, &[("SIMM16", 0)])],
            "s_endpgm" => vec![],
            other => panic!("no case for {other}"),
        };
        body.push(end());
        body
    }

    #[test]
    fn an_unsupported_instruction_refuses_the_program() {
        let instrs = vec![
            mov_v(0, 240),
            vop1(Opcode::VSinF32, 1, 256),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let error = translate_compute(&program(&instrs), &iface())
            .expect_err("v_sin_f32 is not in the C3 subset");
        assert_eq!(
            error,
            ShaderError::Unsupported {
                pc: 1,
                mnemonic: "v_sin_f32"
            }
        );
    }

    #[test]
    fn each_subset_instruction_lowers_to_a_valid_module() {
        let subset = subset();
        assert_eq!(subset.len(), 28, "the subset table and the plan agree");
        for name in subset {
            let instrs = case(name);
            assert!(
                instrs.iter().any(|i| i.opcode.mnemonic() == name),
                "the case for {name} contains it"
            );
            let out = translated(&instrs, &iface());
            assert_eq!(&out.dxil[..4], b"DXBC", "{name}: a container");
            assert!(out.dxil.len() > 32, "{name}: a non-empty container");
            let length =
                u32::from_le_bytes([out.dxil[24], out.dxil[25], out.dxil[26], out.dxil[27]])
                    as usize;
            assert_eq!(length, out.dxil.len(), "{name}: the container length");
        }
    }

    #[test]
    fn user_sgprs_are_read_as_root_constants() {
        // The root constant is stored to window 0, so the read stays live.
        let instrs = vec![
            mov_v(2, 0), // v2 = s0 (user SGPR 0)
            mov_v(4, 128),
            mov_v(5, 128),
            global(Opcode::GlobalStoreDword, 4, 2),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let built = built(&instrs, &iface());
        assert_eq!(built.bindings.len(), 1, "the root-constants CBV");
        let binding = built.bindings[0];
        assert_eq!(
            (
                binding.kind,
                binding.space,
                binding.register,
                binding.dxil_kind
            ),
            (2, 0, 0, 13),
            "a CBV at b0 space 0"
        );
        let loads = calls(&built.module, "dx.op.cbufferLoadLegacy.i32");
        assert_eq!(loads.len(), 1, "one root-constant row read");
        assert_eq!(
            i32_of(&built.module, loads[0][0]),
            Some(59),
            "CBufferLoadLegacy"
        );
        assert_eq!(
            i32_of(&built.module, loads[0][2]),
            Some(0),
            "row 0 (s0..s3)"
        );
        let handles = calls(&built.module, "dx.op.createHandleFromBinding");
        assert_eq!(handles.len(), 1, "one binding handle");
        assert_ne!(
            built.features & 0x200_0000,
            0,
            "the resource descriptor heap is declared"
        );
    }

    #[test]
    fn root_constants_are_declared_at_a_whole_16_byte_row() {
        // A user_sgprs count that is not a multiple of 4 is legal: the CBV covers a whole
        // 16-byte row, because cbufferLoadLegacy reads one. Task 10 must declare the same
        // rounded count as 32-bit root constants.
        let instrs = vec![
            mov_v(2, 0), // v2 = s0
            mov_v(4, 128),
            mov_v(5, 128),
            global(Opcode::GlobalStoreDword, 4, 2),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let mut custom = iface();
        custom.user_sgprs = 5;
        let built = built(&instrs, &custom);
        assert_eq!(
            resource_size(&built.module),
            Some(32),
            "dx.resources: round4(5) dwords = 32 bytes"
        );
        assert!(
            annotate_props(&built.module).contains(&(13, 32)),
            "the CBV handle carries the same 32-byte size"
        );
    }

    #[test]
    fn a_branch_lowers_through_the_uniform_path() {
        // `s_branch 1` splits the program into two blocks; the generic uniform path lowers the
        // unconditional CFG.
        let instrs = vec![
            with(Opcode::SBranch, &[("SIMM16", 1)]),
            mov_v(0, 128),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let out = translate_compute(&program(&instrs), &iface())
            .expect("a branch through the uniform path lowers");
        assert_eq!(&out.dxil[..4], b"DXBC", "a container");
    }

    #[test]
    fn c3_program_instruction_counts_are_pinned() {
        // The shader-compiler rule tracks one count per program so a lowering or optimiser
        // regression shows up in review. These are the counts the C3 shapes in this module's
        // tests produce today; changing any of them needs a reason in the commit.
        let alu: Vec<Instr> = vec![
            mov_v(0, 240), // 0.5f
            mov_v(1, 242), // 1.0f
            vop2(Opcode::VAddF32, 2, 256, 1),
            // The result reaches memory, so the safe optimiser keeps the add.
            mov_v(4, 128),
            mov_v(5, 130),
            global(Opcode::GlobalStoreDword, 4, 2),
            end(),
        ];
        let memory: Vec<Instr> = vec![
            mov_v(2, 128),
            mov_v(3, 130),
            global(Opcode::GlobalLoadDword, 2, 4),
            mov_v(2, 128),
            mov_v(3, 130),
            global(Opcode::GlobalStoreDword, 2, 4),
            end(),
        ];
        let empty: Vec<Instr> = vec![end()];
        let two_stores: Vec<Instr> = vec![
            mov_v(0, 240),
            mov_v(4, 128),
            mov_v(5, 130),
            global(Opcode::GlobalStoreDword, 4, 0),
            mov_v(6, 128),
            mov_v(7, 130),
            global(Opcode::GlobalStoreDword, 6, 0),
            end(),
        ];
        for (name, instrs, expected) in [
            ("straight-line alu", alu, 5),
            ("global load then store", memory, 5),
            ("s_endpgm only", empty, 0),
            ("two stores", two_stores, 4),
        ] {
            let out = translated(&instrs, &iface());
            assert_eq!(
                out.instruction_count, expected,
                "{name}: the emitted instruction count"
            );
        }
    }

    #[test]
    fn sfi0_bits_follow_the_validator_flags() {
        use crate::dxil::opt::Usage;
        assert_eq!(features(&Usage::default()), 0);
        let each = |f: fn(&mut Usage)| {
            let mut u = Usage::default();
            f(&mut u);
            features(&u)
        };
        assert_eq!(each(|u| u.wave_ops = true), 0x4000);
        assert_eq!(each(|u| u.int64 = true), 0x8000);
        assert_eq!(each(|u| u.typed_uav_loads = true), 0x800);
        assert_eq!(each(|u| u.heap_views = true), 0x200_0000);
        assert_eq!(each(|u| u.heap_samplers = true), 0x400_0000);
        assert_eq!(each(|u| u.atomic64 = true), 0x40_0000 | 0x1000_0000);
        assert_eq!(
            shader_flags(&Usage {
                heap_views: true,
                ..Usage::default()
            }),
            1 << 30,
            "the descriptor-heap flag the validator requires"
        );
    }
}
