// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/ir.rs @ 4c60466140f4. Changes: built from emax's decoded `isa::Program` (dword pcs, raw operand codes) with typed errors, the implicit EXEC mask and the lanes it masks off kept apart from operand reads, per-instruction pcs, FLAT's SADDR read, bitset's SCC def, unreachable blocks dropped after renaming, and VIctory's parked-scalar recovery (`unspill`) left to the structuring slice.

//! One-to-one SSA form of a decoded program (spec decision 1: VIctory's IR).
//!
//! Every machine instruction becomes one [`Inst`], except scheduling-only ones (`s_nop`,
//! `s_waitcnt`, `s_inst_prefetch`...), which are dropped. Each register dword is a variable: a
//! read names the [`Value`] it sees, a write defines a new one, and [`Phi`]s merge values where
//! control flow joins. Nothing is raised: an instruction keeps its opcode and decoded fields,
//! so its exact semantics stay with it.
//!
//! Implicit operands are explicit: SCC, M0, and EXEC, which every vector instruction is masked
//! by. A write to a VGPR also reads the register's old value, because lanes disabled in EXEC
//! keep it; those reads are kept in [`Inst::preserved`] so a use-site analysis can tell an
//! operand read from a merge.
//!
//! M0-relative VGPR access (`v_movrels/d/sd_b32`, `v_swaprel_b32`) names its operand's whole
//! possible range: from the encoded register up to the program's VGPR count, all read (and all
//! written, for a destination).
//!
//! [`build`] refuses a program whose decode ended at an unresolved indirect branch
//! ([`ShaderError::Incomplete`]): a partial function is never compiled. VIctory's parked-scalar
//! recovery (a scalar saved into a VGPR lane by `v_writelane_b32` and read back by
//! `v_readlane_b32`) is not ported yet: both stay ordinary VALU operations over a VGPR, which
//! is correct SSA but leaves the cross-lane operation visible to later passes.

mod print;
mod uniformity;

pub use print::print;
pub use uniformity::{Uniformity, uniformity};

use std::collections::{HashMap, HashSet};

use crate::error::ShaderError;
use crate::generated::Encoding;
use crate::isa;
use crate::isa::sp3::{
    IMAGE_ADDRESSES, VOP3_TWO_SOURCES, carries_in, data_dwords, ds_pair, image_addr_dwords,
    opcode_bits, salu_dwords, smem_data_dwords, valu_dwords,
};
use crate::isa::{Flow, flow_of};

/// One register dword, by the codes [`isa::Operand`] uses: 0-105 are `s0`-`s105`, 106/107
/// VCC, 108-123 trap temporaries, 124 M0, 126/127 EXEC. SCC is one bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reg {
    S(u8),
    Scc,
    V(u8),
}

pub const VCC: u8 = 106;
pub const M0: u8 = 124;
pub const EXEC: u8 = 126;

/// An SSA value: the content of one register dword (SCC: one bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Value(pub u32);

/// The name the uniformity analysis takes a value by, as in the spec's interface.
pub type ValueId = Value;

/// A decoded program in SSA form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    pub wave64: bool,
    /// VGPRs `v0` up to this exist; bounds M0-relative access.
    pub vgprs: u16,
    /// In code order, then copies made to give every loop one entry; block 0 is the entry.
    pub blocks: Vec<Block>,
    /// Registers read before any write, with their value on entry: what the hardware or a
    /// called fetch routine set up (user SGPRs, system values, vertex inputs).
    pub inputs: Vec<(Reg, Value)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// Dword program counter of the block's first machine instruction (shared by a block and
    /// its copies).
    pub pc: usize,
    pub preds: Vec<usize>,
    pub phis: Vec<Phi>,
    pub insts: Vec<Inst>,
    pub exit: Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Jump(usize),
    /// `s_cbranch_*`, the block's last instruction.
    Branch {
        taken: usize,
        not_taken: usize,
    },
    /// `s_endpgm` and its variants.
    End,
    /// `s_setpc_b64` to an address held in registers, e.g. the handover to the next half of a
    /// merged hardware stage.
    Indirect,
}

impl Exit {
    pub fn successors(&self) -> Vec<usize> {
        match *self {
            Exit::Jump(b) => vec![b],
            Exit::Branch { taken, not_taken } => vec![taken, not_taken],
            Exit::End | Exit::Indirect => vec![],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phi {
    pub reg: Reg,
    pub value: Value,
    /// One per predecessor, in [`Block::preds`] order.
    pub args: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inst {
    /// Dword program counter of the machine instruction.
    pub pc: usize,
    /// The machine instruction, with its decoded fields.
    pub instr: isa::Instr,
    /// Every register dword read as an operand, with the value it holds.
    pub reads: Vec<(Reg, Value)>,
    /// Every register dword written, with the value it receives.
    pub writes: Vec<(Reg, Value)>,
    /// The EXEC dwords a vector instruction is masked by, with their value.
    pub exec_mask: Vec<(Reg, Value)>,
    /// Destination dwords read only because lanes outside EXEC keep their old value.
    pub preserved: Vec<(Reg, Value)>,
}

impl Inst {
    pub fn name(&self) -> &'static str {
        self.instr.opcode.mnemonic()
    }

    /// The value `reg` holds when this instruction reads it, as an operand or because masked
    /// lanes keep it.
    pub fn read(&self, reg: Reg) -> Option<Value> {
        self.reads
            .iter()
            .chain(&self.preserved)
            .chain(&self.exec_mask)
            .find(|pair| pair.0 == reg)
            .map(|pair| pair.1)
    }

    /// The value this instruction writes to `reg`.
    pub fn write(&self, reg: Reg) -> Option<Value> {
        self.writes.iter().find(|w| w.0 == reg).map(|w| w.1)
    }

    /// Every register dword this instruction reads: operands, the mask, and preserved values.
    fn all_reads(&self) -> impl Iterator<Item = Reg> + '_ {
        self.reads
            .iter()
            .chain(&self.exec_mask)
            .chain(&self.preserved)
            .map(|pair| pair.0)
    }
}

/// Builds the SSA form of a decoded program; `vgprs` is the program's VGPR count.
///
/// Fails on instructions the IR cannot express yet ([`ShaderError::Unsupported`]) and on a
/// program whose decode is incomplete ([`ShaderError::Incomplete`]).
pub fn build(program: &isa::Program, wave64: bool, vgprs: u16) -> Result<Function, ShaderError> {
    if let Some(&pc) = program.omitted.first() {
        return Err(ShaderError::Incomplete { pc });
    }
    if vgprs > 256 {
        return Err(ShaderError::Malformed {
            pc: 0,
            what: "more than 256 VGPRs",
        });
    }
    let lanes = 1 + u8::from(wave64);
    let list: Vec<(usize, isa::Instr)> = program
        .instrs
        .iter()
        .map(|(&pc, instr)| (pc, instr.clone()))
        .collect();
    let len = list
        .last()
        .map_or(0, |(pc, instr)| pc + usize::from(instr.len));

    let mut flows = Vec::with_capacity(list.len());
    let mut leaders = vec![0];
    for (i, (pc, instr)) in list.iter().enumerate() {
        let next = pc + usize::from(instr.len);
        let flow = flow_of(instr, *pc, next, len, &program.instrs)?;
        if let Flow::Jump(t) | Flow::Branch(t) = flow {
            leaders.push(t);
        }
        if flow != Flow::Next
            && let Some((next_pc, _)) = list.get(i + 1)
        {
            leaders.push(*next_pc);
        }
        flows.push(flow);
    }
    leaders.sort_unstable();
    leaders.dedup();
    let block_at = |pc: usize| {
        leaders
            .binary_search(&pc)
            .map_err(|_| ShaderError::Malformed {
                pc,
                what: "a branch into the middle of a block",
            })
    };

    let mut blocks: Vec<Block> = leaders
        .iter()
        .map(|&pc| Block {
            pc,
            preds: Vec::new(),
            phis: Vec::new(),
            insts: Vec::new(),
            exit: Exit::End,
        })
        .collect();
    let next_pcs: Vec<Option<usize>> = (0..list.len())
        .map(|i| list.get(i + 1).map(|(pc, _)| *pc))
        .collect();
    for (n, (pc, instr)) in list.iter().enumerate() {
        let flow = flows[n];
        let b = leaders.partition_point(|&leader| leader <= *pc) - 1;
        let name = instr.opcode.mnemonic();
        let next = next_pcs[n];
        let ends = flow != Flow::Next || next.is_none_or(|n| leaders.binary_search(&n).is_ok());
        if ends {
            let fallthrough = || {
                next.ok_or(ShaderError::Malformed {
                    pc: *pc,
                    what: "the code falls off its end",
                })
                .and_then(block_at)
            };
            blocks[b].exit = match flow {
                Flow::Next => Exit::Jump(fallthrough()?),
                Flow::Jump(t) => Exit::Jump(block_at(t)?),
                Flow::Branch(t) => Exit::Branch {
                    taken: block_at(t)?,
                    not_taken: fallthrough()?,
                },
                Flow::Stop if name == "s_setpc_b64" => Exit::Indirect,
                Flow::Stop => Exit::End,
                Flow::Omit => return Err(ShaderError::Incomplete { pc: *pc }),
            };
        }
        if let Some(effects) = effects(instr, *pc, lanes, vgprs)? {
            let preserved: Vec<Reg> = effects
                .writes
                .iter()
                .filter(|w| matches!(w, Reg::V(_)) && !effects.reads.contains(w))
                .copied()
                .collect();
            let unset = |regs: Vec<Reg>| regs.into_iter().map(|r| (r, NONE)).collect();
            blocks[b].insts.push(Inst {
                pc: *pc,
                instr: instr.clone(),
                reads: unset(effects.reads),
                writes: unset(effects.writes),
                exec_mask: unset(effects.exec_mask),
                preserved: unset(preserved),
            });
        }
    }
    link(&mut blocks);
    if !blocks[0].preds.is_empty() {
        return Err(ShaderError::Malformed {
            pc: 0,
            what: "a branch to the program entry",
        });
    }
    split_irreducible(&mut blocks)?;

    Ok(rename(blocks, wave64, vgprs))
}

/// Scheduling hints, performance counters and tracing: no effect on results.
const DROPPED: &[&str] = &[
    "s_nop",
    "s_waitcnt",
    "s_waitcnt_vscnt",
    "s_waitcnt_vmcnt",
    "s_waitcnt_expcnt",
    "s_waitcnt_lgkmcnt",
    "s_waitcnt_depctr",
    "s_wait_idle",
    "s_inst_prefetch",
    "s_clause",
    "s_setprio",
    "s_sleep",
    "s_ttracedata",
    "s_ttracedata_imm",
    "s_incperflevel",
    "s_decperflevel",
    "v_nop",
    "v_pipeflush",
    "v_clrexcp",
];

/// Registers an instruction reads and writes, one per dword, and the EXEC dwords it is masked
/// by.
#[derive(Default)]
struct Effects {
    reads: Vec<Reg>,
    writes: Vec<Reg>,
    exec_mask: Vec<Reg>,
}

impl Effects {
    fn read(&mut self, op: Regs, lanes: u8, vgprs: u16, pc: usize) -> Result<(), ShaderError> {
        push(op, lanes, vgprs, &mut self.reads).map_err(|()| too_wide(pc))
    }

    fn write(&mut self, op: Regs, lanes: u8, vgprs: u16, pc: usize) -> Result<(), ShaderError> {
        push(op, lanes, vgprs, &mut self.writes).map_err(|()| too_wide(pc))
    }
}

fn too_wide(pc: usize) -> ShaderError {
    ShaderError::Malformed {
        pc,
        what: "an operand names more register dwords than the register file has",
    }
}

/// The register dwords one operand names, before codes become [`Reg`]s.
#[derive(Clone, Copy)]
enum Regs {
    None,
    /// An 8- or 9-bit operand code: a scalar register, lane mask, SCC or M0 by number, or an
    /// inline constant that names no register.
    Scalar {
        code: u32,
        dwords: u8,
    },
    /// An 8-bit VGPR field.
    Vector {
        reg: u32,
        dwords: u8,
    },
    /// A 9-bit operand code that must be a VGPR, spanning it up to the program's VGPR count.
    Indexed {
        base: u32,
    },
}

/// A 9-bit VALU source field: 256 and up is a VGPR, below that a scalar code.
fn source(code: u32, dwords: u8) -> Regs {
    if code >= 256 {
        Regs::Vector {
            reg: code - 256,
            dwords,
        }
    } else {
        Regs::Scalar { code, dwords }
    }
}

fn vector(reg: u32, dwords: u8) -> Regs {
    Regs::Vector { reg, dwords }
}

fn scalar(code: u32, dwords: u8) -> Regs {
    Regs::Scalar { code, dwords }
}

fn push(op: Regs, lanes: u8, vgprs: u16, out: &mut Vec<Reg>) -> Result<(), ()> {
    match op {
        Regs::None => Ok(()),
        Regs::Scalar { code, dwords } => scalar_regs(code, dwords, lanes, out),
        Regs::Vector { reg, dwords } => vector_regs(reg, dwords, out),
        Regs::Indexed { base } => {
            if base < 256 || base >= 256 + u32::from(vgprs) {
                return Err(());
            }
            out.extend((base - 256..u32::from(vgprs)).map(|r| Reg::V(r as u8)));
            Ok(())
        }
    }
}

/// Appends the register dwords a scalar operand code names.
fn scalar_regs(code: u32, dwords: u8, lanes: u8, out: &mut Vec<Reg>) -> Result<(), ()> {
    match code {
        0..=127 => {
            if code == 125 {
                return Ok(()); // null reads as zero
            }
            let end = code + u32::from(dwords);
            if end > 128 {
                return Err(());
            }
            out.extend((code..end).map(|c| Reg::S(c as u8)));
            Ok(())
        }
        // `vccz`, `execz`, `scc` and `lds_direct` read the register behind them; `lds_direct`
        // takes the LDS address from M0 (VIctory's reading).
        251 => {
            mask(VCC, lanes, out);
            Ok(())
        }
        252 => {
            mask(EXEC, lanes, out);
            Ok(())
        }
        253 => {
            out.push(Reg::Scc);
            Ok(())
        }
        254 => {
            out.push(Reg::S(M0));
            Ok(())
        }
        _ => Ok(()),
    }
}

fn vector_regs(reg: u32, dwords: u8, out: &mut Vec<Reg>) -> Result<(), ()> {
    let end = reg + u32::from(dwords);
    if end > 256 {
        return Err(());
    }
    out.extend((reg..end).map(|r| Reg::V(r as u8)));
    Ok(())
}

fn mask(base: u8, lanes: u8, out: &mut Vec<Reg>) {
    out.extend((0..lanes).map(|i| Reg::S(base + i)));
}

fn get(instr: &isa::Instr, name: &str, pc: usize) -> Result<u32, ShaderError> {
    instr.fields.get(name).ok_or(ShaderError::Malformed {
        pc,
        what: "an operand field its encoding does not declare",
    })
}

fn bit(instr: &isa::Instr, name: &str) -> bool {
    instr.fields.get(name).is_some_and(|value| value & 1 == 1)
}

fn is_scalar(encoding: Encoding) -> bool {
    matches!(
        encoding,
        Encoding::Sop1
            | Encoding::Sop1InstLiteral
            | Encoding::Sop2
            | Encoding::Sop2InstLiteral
            | Encoding::Sopc
            | Encoding::SopcInstLiteral
            | Encoding::Sopk
            | Encoding::SopkInstLiteral
            | Encoding::Sopp
            | Encoding::Smem
    )
}

/// The encodings whose operands are scalar ALU operands (SOP1, SOP2, SOPC, SOPK).
fn is_scalar_alu(encoding: Encoding) -> bool {
    is_scalar(encoding) && !matches!(encoding, Encoding::Sopp | Encoding::Smem)
}

/// Registers an instruction reads and writes, or `None` if the IR drops it.
fn effects(
    instr: &isa::Instr,
    pc: usize,
    lanes: u8,
    vgprs: u16,
) -> Result<Option<Effects>, ShaderError> {
    let name = instr.opcode.mnemonic();
    if DROPPED.contains(&name) {
        return Ok(None);
    }
    let unsupported = || ShaderError::Unsupported { pc, mnemonic: name };
    let mut e = Effects::default();
    match instr.encoding {
        Encoding::Sop1
        | Encoding::Sop1InstLiteral
        | Encoding::Sop2
        | Encoding::Sop2InstLiteral
        | Encoding::Sopc
        | Encoding::SopcInstLiteral
        | Encoding::Sopk
        | Encoding::SopkInstLiteral => {
            if name.starts_with("s_movrel")
                || name.starts_with("s_subvector_loop")
                || matches!(name, "s_call_b64" | "s_rfe_b64")
            {
                return Err(unsupported());
            }
            let (dst_dwords, src_dwords) = salu_dwords(name);
            let destination = match instr.encoding {
                Encoding::Sopc | Encoding::SopcInstLiteral => None,
                Encoding::Sopk | Encoding::SopkInstLiteral => match name {
                    "s_setreg_imm32_b32" | "s_version" => None,
                    n if n.starts_with("s_cmpk_") || n == "s_setreg_b32" => None,
                    _ => Some((get(instr, "SDST", pc)?, 1 + u8::from(name == "s_call_b64"))),
                },
                _ => match name {
                    "s_setpc_b64" => None,
                    _ => Some((get(instr, "SDST", pc)?, dst_dwords)),
                },
            };
            let sources: Vec<(u32, u8)> = match instr.encoding {
                Encoding::Sop2 | Encoding::Sop2InstLiteral => vec![
                    (get(instr, "SSRC0", pc)?, src_dwords[0]),
                    (get(instr, "SSRC1", pc)?, src_dwords[1]),
                ],
                Encoding::Sopc | Encoding::SopcInstLiteral => vec![
                    (get(instr, "SSRC0", pc)?, src_dwords[0]),
                    (get(instr, "SSRC1", pc)?, src_dwords[1]),
                ],
                Encoding::Sopk | Encoding::SopkInstLiteral => match name {
                    "s_setreg_imm32_b32" | "s_version" => Vec::new(),
                    n if n.starts_with("s_cmpk_") || n == "s_setreg_b32" => {
                        vec![(get(instr, "SDST", pc)?, 1)]
                    }
                    _ => Vec::new(),
                },
                _ => match name {
                    "s_getpc_b64" => Vec::new(),
                    _ => vec![(get(instr, "SSRC0", pc)?, src_dwords[0])],
                },
            };
            for (code, dwords) in sources {
                e.read(scalar(code, dwords), lanes, vgprs, pc)?;
            }
            if let Some((code, dwords)) = destination {
                let first = e.writes.len();
                e.write(scalar(code, dwords), lanes, vgprs, pc)?;
                // These change (or may keep) the destination's old value.
                if name.starts_with("s_bitset")
                    || name.starts_with("s_cmov")
                    || matches!(name, "s_addk_i32" | "s_mulk_i32")
                {
                    let old = e.writes[first..].to_vec();
                    e.reads.extend(old);
                }
            }
            if matches!(name, "s_addc_u32" | "s_subb_u32" | "s_cmovk_i32")
                || name.starts_with("s_cselect_")
                || name.starts_with("s_cmov_")
            {
                e.reads.push(Reg::Scc);
            }
            if name.contains("saveexec") || name.contains("wrexec") {
                mask(EXEC, lanes, &mut e.reads);
                mask(EXEC, lanes, &mut e.writes);
            }
            if writes_scc(instr.encoding, name) {
                e.writes.push(Reg::Scc);
            }
        }
        Encoding::Sopp => match name {
            "s_cbranch_scc0" | "s_cbranch_scc1" => e.reads.push(Reg::Scc),
            "s_cbranch_vccz" | "s_cbranch_vccnz" => mask(VCC, lanes, &mut e.reads),
            "s_cbranch_execz" | "s_cbranch_execnz" => mask(EXEC, lanes, &mut e.reads),
            "s_sendmsg" | "s_sendmsghalt" => e.reads.push(Reg::S(M0)),
            "s_endpgm"
            | "s_endpgm_saved"
            | "s_endpgm_ordered_ps_done"
            | "s_code_end"
            | "s_branch"
            | "s_barrier"
            | "s_icache_inv"
            | "s_wakeup"
            | "s_round_mode"
            | "s_denorm_mode" => {}
            _ => return Err(unsupported()),
        },
        Encoding::Smem => {
            let sdata = match smem_data_dwords(name) {
                Some(dwords) => Some((get(instr, "SDATA", pc)?, dwords)),
                None if name.starts_with("s_dcache_discard") => None,
                None if matches!(name, "s_gl1_inv" | "s_dcache_inv" | "s_dcache_wb") => None,
                None => return Err(unsupported()),
            };
            match name {
                "s_memtime" | "s_memrealtime" | "s_get_waveid_in_workgroup" => {
                    let (code, dwords) = sdata.ok_or_else(unsupported)?;
                    e.write(scalar(code, dwords), lanes, vgprs, pc)?;
                }
                _ if name.contains("_load_") || name.contains("_store_") => {
                    let base = 2 + 2 * u8::from(name.starts_with("s_buffer_"));
                    e.read(scalar(get(instr, "SBASE", pc)? * 2, base), lanes, vgprs, pc)?;
                    e.read(scalar(get(instr, "SOFFSET", pc)?, 1), lanes, vgprs, pc)?;
                    let (code, dwords) = sdata.ok_or_else(unsupported)?;
                    if name.contains("_load_") {
                        e.write(scalar(code, dwords), lanes, vgprs, pc)?;
                    } else {
                        e.read(scalar(code, dwords), lanes, vgprs, pc)?;
                    }
                }
                _ => return Err(unsupported()),
            }
        }
        Encoding::Vintrp => {
            if name != "v_interp_mov_f32" {
                e.read(vector(get(instr, "VSRC", pc)?, 1), lanes, vgprs, pc)?;
            }
            e.reads.push(Reg::S(M0));
            e.write(vector(get(instr, "VDST", pc)?, 1), lanes, vgprs, pc)?;
        }
        Encoding::Ds => {
            let ty = data_dwords(name);
            let pair = ds_pair(name);
            let returns = name.contains("read")
                || name.contains("_rtn")
                || matches!(
                    name,
                    "ds_swizzle_b32"
                        | "ds_permute_b32"
                        | "ds_bpermute_b32"
                        | "ds_append"
                        | "ds_consume"
                        | "ds_ordered_count"
                );
            let no_addr = name.starts_with("ds_gws")
                || name.contains("addtid")
                || matches!(name, "ds_nop" | "ds_append" | "ds_consume");
            let data_count: u8 = if name.contains("read")
                || name.contains("src2")
                || matches!(
                    name,
                    "ds_swizzle_b32"
                        | "ds_nop"
                        | "ds_append"
                        | "ds_consume"
                        | "ds_ordered_count"
                        | "ds_gws_sema_v"
                        | "ds_gws_sema_p"
                        | "ds_gws_sema_release_all"
                ) {
                0
            } else if pair || name.contains("cmpst") || name.contains("mskor") {
                2
            } else {
                1
            };
            if !no_addr {
                e.read(vector(get(instr, "ADDR", pc)?, 1), lanes, vgprs, pc)?;
            }
            for data in ["DATA0", "DATA1"].into_iter().take(usize::from(data_count)) {
                e.read(vector(get(instr, data, pc)?, ty), lanes, vgprs, pc)?;
            }
            if returns {
                e.write(
                    vector(get(instr, "VDST", pc)?, ty * (1 + u8::from(pair))),
                    lanes,
                    vgprs,
                    pc,
                )?;
            }
            if bit(instr, "GDS")
                || name.starts_with("ds_gws")
                || name.contains("addtid")
                || matches!(name, "ds_ordered_count" | "ds_append" | "ds_consume")
            {
                e.reads.push(Reg::S(M0));
            }
        }
        Encoding::Mubuf | Encoding::Mtbuf => {
            let offen = bit(instr, "OFFEN");
            let idxen = bit(instr, "IDXEN");
            let tfe = bit(instr, "TFE");
            if offen || idxen {
                e.read(
                    vector(get(instr, "VADDR", pc)?, 1 + u8::from(offen && idxen)),
                    lanes,
                    vgprs,
                    pc,
                )?;
            }
            e.read(scalar(get(instr, "SRSRC", pc)? * 4, 4), lanes, vgprs, pc)?;
            e.read(source(get(instr, "SOFFSET", pc)?, 1), lanes, vgprs, pc)?;
            if bit(instr, "LDS") {
                e.reads.push(Reg::S(M0));
            }
            if !name.ends_with("_inv") {
                let dwords = data_dwords(name) + u8::from(tfe);
                if name.contains("_load_") {
                    if !bit(instr, "LDS") {
                        e.write(vector(get(instr, "VDATA", pc)?, dwords), lanes, vgprs, pc)?;
                    }
                } else if name.contains("_store_") {
                    e.read(vector(get(instr, "VDATA", pc)?, dwords), lanes, vgprs, pc)?;
                } else if name.contains("_atomic_") {
                    e.read(vector(get(instr, "VDATA", pc)?, dwords), lanes, vgprs, pc)?;
                    if bit(instr, "GLC") {
                        let result = if name.contains("cmpswap") {
                            dwords / 2
                        } else {
                            dwords
                        };
                        e.write(vector(get(instr, "VDATA", pc)?, result), lanes, vgprs, pc)?;
                    }
                } else {
                    return Err(unsupported());
                }
            }
        }
        Encoding::Mimg | Encoding::MimgNsa1 | Encoding::MimgNsa2 | Encoding::MimgNsa3 => {
            let dim = get(instr, "DIM", pc)? as u8;
            let dmask = get(instr, "DMASK", pc)?;
            let a16 = bit(instr, "A16");
            let d16 = bit(instr, "D16");
            let r128 = bit(instr, "R128");
            let tfe = bit(instr, "TFE");
            let lwe = bit(instr, "LWE");
            let mut data = if name.starts_with("image_gather4") {
                4
            } else {
                dmask.count_ones().max(1) as u8
            };
            if d16 {
                data = data.div_ceil(2);
            }
            let data = data + u8::from(tfe || lwe);
            let count = image_addr_dwords(name, dim, a16);
            if get(instr, "NSA", pc)? == 0 {
                e.read(vector(get(instr, "VADDR", pc)?, count), lanes, vgprs, pc)?;
            } else {
                for index in 0..usize::from(count) {
                    let field = IMAGE_ADDRESSES.get(index).copied().unwrap_or("VADDR");
                    e.read(vector(get(instr, field, pc)?, 1), lanes, vgprs, pc)?;
                }
            }
            e.read(
                scalar(get(instr, "SRSRC", pc)? * 4, if r128 { 4 } else { 8 }),
                lanes,
                vgprs,
                pc,
            )?;
            let sampled = ["image_sample", "image_gather4", "image_get_lod"]
                .iter()
                .any(|prefix| name.starts_with(prefix));
            if sampled {
                e.read(scalar(get(instr, "SSAMP", pc)? * 4, 4), lanes, vgprs, pc)?;
            }
            if name.contains("_store") {
                e.read(vector(get(instr, "VDATA", pc)?, data), lanes, vgprs, pc)?;
            } else if name.contains("_atomic_") {
                e.read(vector(get(instr, "VDATA", pc)?, data), lanes, vgprs, pc)?;
                if bit(instr, "GLC") {
                    let result = if name.contains("cmpswap") {
                        data / 2
                    } else {
                        data
                    };
                    e.write(vector(get(instr, "VDATA", pc)?, result), lanes, vgprs, pc)?;
                }
            } else {
                e.write(vector(get(instr, "VDATA", pc)?, data), lanes, vgprs, pc)?;
            }
        }
        Encoding::Flat | Encoding::FlatGlbl | Encoding::FlatScratch => {
            let saddr = get(instr, "SADDR", pc)?;
            let glc = bit(instr, "GLC");
            let dwords = data_dwords(name);
            let load = name.contains("_load_");
            let atomic = name.contains("_atomic_");
            let addr = match instr.encoding {
                Encoding::Flat => Some((get(instr, "ADDR", pc)?, 2)),
                Encoding::FlatGlbl => Some((get(instr, "ADDR", pc)?, 1 + u8::from(saddr == 125))),
                _ => {
                    if saddr == 125 {
                        Some((get(instr, "ADDR", pc)?, 1))
                    } else {
                        None
                    }
                }
            };
            let ret = if atomic && name.contains("cmpswap") {
                dwords / 2
            } else {
                dwords
            };
            if load || atomic && glc {
                e.write(vector(get(instr, "VDST", pc)?, ret), lanes, vgprs, pc)?;
            }
            if let Some((code, span)) = addr {
                e.read(vector(code, span), lanes, vgprs, pc)?;
            }
            if !load {
                e.read(vector(get(instr, "DATA", pc)?, dwords), lanes, vgprs, pc)?;
            }
            // The SGPR base is part of the address for all three. FLAT's is 64-bit and LLVM's
            // text does not spell it (the field is implied), but the hardware adds it:
            // `flat_load_dword v1, v[2:3], s[0:1]` reads s0 and s1. SCRATCH's SGPR is one dword.
            let span = if instr.encoding == Encoding::FlatScratch {
                1
            } else {
                2
            };
            e.read(scalar(saddr, span), lanes, vgprs, pc)?;
        }
        Encoding::Exp => {
            let compr = bit(instr, "COMPR");
            let en = get(instr, "EN", pc)?;
            for index in 0..4u32 {
                if en >> index & 1 == 1 {
                    let slot = if compr { index / 2 } else { index };
                    let field = EXPORT_SOURCES
                        .get(slot as usize)
                        .copied()
                        .unwrap_or("VSRC0");
                    e.read(vector(get(instr, field, pc)?, 1), lanes, vgprs, pc)?;
                }
            }
        }
        encoding if is_valu(encoding) => {
            valu_effects(instr, pc, lanes, vgprs, &mut e)?;
        }
        _ => return Err(unsupported()),
    }
    if !is_scalar(instr.encoding) {
        mask(EXEC, lanes, &mut e.exec_mask);
    }
    let mut seen = Vec::with_capacity(e.reads.len());
    e.reads.retain(|reg| {
        let new = !seen.contains(reg);
        seen.push(*reg);
        new
    });
    Ok(Some(e))
}

const EXPORT_SOURCES: [&str; 4] = ["VSRC0", "VSRC1", "VSRC2", "VSRC3"];

fn is_valu(encoding: Encoding) -> bool {
    matches!(
        encoding,
        Encoding::Vop1
            | Encoding::Vop1InstLiteral
            | Encoding::Vop1VopSdwa
            | Encoding::Vop1VopDpp8
            | Encoding::Vop1VopDpp16
            | Encoding::Vop2
            | Encoding::Vop2InstLiteral
            | Encoding::Vop2VopSdwa
            | Encoding::Vop2VopSdwaSdstEnc
            | Encoding::Vop2VopDpp8
            | Encoding::Vop2VopDpp16
            | Encoding::Vopc
            | Encoding::VopcInstLiteral
            | Encoding::VopcVopSdwaSdstEnc
            | Encoding::Vop3
            | Encoding::Vop3InstLiteral
            | Encoding::Vop3SdstEnc
            | Encoding::Vop3SdstEncInstLiteral
            | Encoding::Vop3p
            | Encoding::Vop3pInstLiteral
    )
}

/// The VALU encodings: one destination (or a lane mask), up to three sources and an optional
/// carry-out.
fn valu_effects(
    instr: &isa::Instr,
    pc: usize,
    lanes: u8,
    vgprs: u16,
    e: &mut Effects,
) -> Result<(), ShaderError> {
    let name = instr.opcode.mnemonic();
    let encoding = instr.encoding;
    let (dst_dwords, src_dwords) = valu_dwords(name);
    let vop3p = matches!(encoding, Encoding::Vop3p | Encoding::Vop3pInstLiteral);
    let compare = match encoding {
        Encoding::Vopc | Encoding::VopcInstLiteral | Encoding::VopcVopSdwaSdstEnc => true,
        Encoding::Vop3
        | Encoding::Vop3InstLiteral
        | Encoding::Vop3SdstEnc
        | Encoding::Vop3SdstEncInstLiteral => !vop3p && opcode_bits(instr) < 0x100,
        _ => false,
    };
    let (src_indexed, dst_indexed) = match name {
        "v_movrels_b32" => (true, false),
        "v_movreld_b32" => (false, true),
        "v_movrelsd_b32" | "v_movrelsd_2_b32" | "v_swaprel_b32" => (true, true),
        _ => (false, false),
    };
    let indexed = |op: Regs| -> Result<Regs, ShaderError> {
        match op {
            Regs::Vector { reg, .. } => Ok(Regs::Indexed { base: 256 + reg }),
            _ => Err(ShaderError::Malformed {
                pc,
                what: "a relative VGPR access whose base is not a VGPR",
            }),
        }
    };
    let mut sources: Vec<Regs> = Vec::new();
    let destination: Regs;
    let mut carry = Regs::None;
    match encoding {
        Encoding::Vop1 | Encoding::Vop1InstLiteral => {
            let src0 = get(instr, "SRC0", pc)?;
            let src0 = source(src0, src_dwords[0]);
            sources.push(if src_indexed { indexed(src0)? } else { src0 });
            let vdst = get(instr, "VDST", pc)?;
            destination = if matches!(name, "v_readlane_b32" | "v_readfirstlane_b32") {
                scalar(vdst, 1)
            } else if dst_indexed {
                Regs::Indexed { base: 256 + vdst }
            } else {
                vector(vdst, dst_dwords)
            };
        }
        Encoding::Vop1VopSdwa => {
            // `S0` set means the 8-bit field is a scalar code; clear, a VGPR base.
            let mut src0 = get(instr, "VSRC0", pc)?;
            if get(instr, "S0", pc)? == 0 {
                src0 += 256;
            }
            let src0 = source(src0, src_dwords[0]);
            sources.push(if src_indexed { indexed(src0)? } else { src0 });
            destination = vector(get(instr, "VDST", pc)?, dst_dwords);
        }
        Encoding::Vop1VopDpp8 | Encoding::Vop1VopDpp16 => {
            let src0 = vector(get(instr, "VSRC0", pc)?, src_dwords[0]);
            sources.push(if src_indexed { indexed(src0)? } else { src0 });
            destination = vector(get(instr, "VDST", pc)?, dst_dwords);
        }
        Encoding::Vop2 | Encoding::Vop2InstLiteral => {
            let src0 = source(get(instr, "SRC0", pc)?, src_dwords[0]);
            sources.push(if src_indexed { indexed(src0)? } else { src0 });
            sources.push(vector(get(instr, "VSRC1", pc)?, src_dwords[1]));
            if carries_in(name) {
                sources.push(scalar(u32::from(VCC), lanes));
            }
            if name.ends_with("_co_ci_u32") {
                carry = scalar(u32::from(VCC), lanes);
            }
            destination = if dst_indexed {
                Regs::Indexed {
                    base: 256 + get(instr, "VDST", pc)?,
                }
            } else {
                vector(get(instr, "VDST", pc)?, dst_dwords)
            };
        }
        Encoding::Vop2VopSdwa | Encoding::Vop2VopSdwaSdstEnc => {
            let mut src0 = get(instr, "VSRC0", pc)?;
            if get(instr, "S0", pc)? == 0 {
                src0 += 256;
            }
            let mut src1 = get(instr, "VSRC1", pc)?;
            if get(instr, "S1", pc)? == 0 {
                src1 += 256;
            }
            sources.push(source(src0, src_dwords[0]));
            sources.push(source(src1, src_dwords[1]));
            if carries_in(name) {
                sources.push(scalar(u32::from(VCC), lanes));
            }
            destination = vector(get(instr, "VDST", pc)?, dst_dwords);
            if instr.fields.get("SDST").is_some() && bit(instr, "SD") {
                carry = scalar(get(instr, "SDST", pc)?, lanes);
            } else if name.ends_with("_co_ci_u32") {
                carry = scalar(u32::from(VCC), lanes);
            }
        }
        Encoding::Vop2VopDpp8 | Encoding::Vop2VopDpp16 => {
            sources.push(vector(get(instr, "VSRC0", pc)?, src_dwords[0]));
            sources.push(vector(get(instr, "VSRC1", pc)?, src_dwords[1]));
            if carries_in(name) {
                sources.push(scalar(u32::from(VCC), lanes));
            }
            destination = vector(get(instr, "VDST", pc)?, dst_dwords);
        }
        Encoding::Vopc | Encoding::VopcInstLiteral => {
            sources.push(source(get(instr, "SRC0", pc)?, src_dwords[0]));
            sources.push(vector(get(instr, "VSRC1", pc)?, src_dwords[1]));
            let mask = if name.starts_with("v_cmpx") {
                EXEC
            } else {
                VCC
            };
            destination = scalar(u32::from(mask), lanes);
        }
        Encoding::VopcVopSdwaSdstEnc => {
            let mut src0 = get(instr, "VSRC0", pc)?;
            if get(instr, "S0", pc)? == 0 {
                src0 += 256;
            }
            let mut src1 = get(instr, "VSRC1", pc)?;
            if get(instr, "S1", pc)? == 0 {
                src1 += 256;
            }
            sources.push(source(src0, src_dwords[0]));
            sources.push(source(src1, src_dwords[1]));
            destination = if bit(instr, "SD") {
                scalar(get(instr, "SDST", pc)?, lanes)
            } else {
                let mask = if name.starts_with("v_cmpx") {
                    EXEC
                } else {
                    VCC
                };
                scalar(u32::from(mask), lanes)
            };
        }
        _ => {
            let bits = opcode_bits(instr);
            let carry_in = carries_in(name);
            let count = if vop3p {
                if name.starts_with("v_pk_") && !name.contains("_fma_") && !name.contains("_mad_") {
                    2
                } else {
                    3
                }
            } else if bits < 0x100 {
                2
            } else if bits < 0x140 {
                2 + usize::from(carry_in)
            } else if (0x180..0x200).contains(&bits) {
                1
            } else if VOP3_TWO_SOURCES.contains(&name) {
                2
            } else {
                3
            };
            for (index, &dwords) in src_dwords.iter().enumerate().take(count) {
                let field = ["SRC0", "SRC1", "SRC2"]
                    .get(index)
                    .copied()
                    .unwrap_or("SRC2");
                // VOP3 interpolation: the first source is an attribute, not a register.
                if index == 0 && name.starts_with("v_interp_") {
                    continue;
                }
                let code = get(instr, field, pc)?;
                if index == 2 && carry_in {
                    // The carry arrives in VCC, after the encoded sources.
                    sources.push(source(code, lanes));
                } else if index == 0 && src_indexed {
                    sources.push(indexed(source(code, dwords))?);
                } else {
                    sources.push(source(code, dwords));
                }
            }
            let vdst = get(instr, "VDST", pc)?;
            if compare {
                // `v_cmpx` writes EXEC; its encoded VDST is not a destination.
                destination = if name.starts_with("v_cmpx") {
                    scalar(u32::from(EXEC), lanes)
                } else {
                    scalar(vdst, lanes)
                };
            } else if dst_indexed {
                destination = Regs::Indexed { base: 256 + vdst };
            } else {
                destination = vector(vdst, dst_dwords);
            }
            if !compare && let Some(sdst) = instr.fields.get("SDST") {
                carry = scalar(sdst, lanes);
            }
        }
    }
    let first_source = sources.first().copied();
    for source in sources {
        e.read(source, lanes, vgprs, pc)?;
    }
    e.write(destination, lanes, vgprs, pc)?;
    e.write(carry, lanes, vgprs, pc)?;
    match name {
        // A swap exchanges its two registers: each is read as well as written.
        "v_swap_b32" | "v_swaprel_b32" => {
            if let Some(source) = first_source {
                e.write(source, lanes, vgprs, pc)?;
            }
            e.read(destination, lanes, vgprs, pc)?;
        }
        // `v_div_fmas_*` takes its carry in from VCC, which no field names.
        "v_div_fmas_f32" | "v_div_fmas_f64" => mask(VCC, lanes, &mut e.reads),
        _ => {}
    }
    // `v[reg + M0]` and the interpolators index by M0.
    if name.starts_with("v_interp_") || src_indexed || dst_indexed {
        e.reads.push(Reg::S(M0));
    }
    Ok(())
}

/// Scalar ALU opcodes that set SCC (carry, overflow, comparison, or "result is not zero").
fn writes_scc(encoding: Encoding, name: &str) -> bool {
    match encoding {
        Encoding::Sopc | Encoding::SopcInstLiteral => true,
        Encoding::Sopk | Encoding::SopkInstLiteral => {
            name.starts_with("s_cmpk_") || name == "s_addk_i32"
        }
        _ => {
            let stem = name.split('_').nth(1).unwrap_or("");
            name.contains("saveexec")
                || name.contains("wrexec")
                // VIctory's table omits these two. AMD's ISA sets SCC to the bit's previous
                // value, so a following `s_cbranch_scc*`, `s_addc_u32` or `s_cselect_*` would
                // otherwise read the SCC from before: a silent wrong value in SSA.
                || matches!(stem, "bitset0" | "bitset1")
                || matches!(
                    stem,
                    "add"
                        | "sub"
                        | "addc"
                        | "subb"
                        | "min"
                        | "max"
                        | "and"
                        | "or"
                        | "xor"
                        | "andn2"
                        | "orn2"
                        | "nand"
                        | "nor"
                        | "xnor"
                        | "lshl"
                        | "lshr"
                        | "ashr"
                        | "bfe"
                        | "absdiff"
                        | "lshl1"
                        | "lshl2"
                        | "lshl3"
                        | "lshl4"
                        | "not"
                        | "wqm"
                        | "bcnt0"
                        | "bcnt1"
                        | "quadmask"
                        | "abs"
                )
        }
    }
}

/// Placeholder before renaming.
const NONE: Value = Value(u32::MAX);
/// Scalar codes 0-255, SCC, VGPRs 0-255.
const REGS: usize = 256 + 1 + 256;
type RegSet = [u64; REGS.div_ceil(64)];

fn index(reg: Reg) -> usize {
    match reg {
        Reg::S(c) => usize::from(c),
        Reg::Scc => 256,
        Reg::V(r) => 257 + usize::from(r),
    }
}

fn reg_at(i: usize) -> Reg {
    match i {
        0..256 => Reg::S(i as u8),
        256 => Reg::Scc,
        _ => Reg::V((i - 257) as u8),
    }
}

fn insert(set: &mut RegSet, reg: Reg) {
    let i = index(reg);
    set[i / 64] |= 1 << (i % 64);
}

fn contains(set: &RegSet, reg: Reg) -> bool {
    let i = index(reg);
    set[i / 64] >> (i % 64) & 1 != 0
}

/// In [`Reg`] order, which is also index order.
fn members(set: &RegSet) -> impl Iterator<Item = Reg> + '_ {
    (0..REGS)
        .filter(|&i| set[i / 64] >> (i % 64) & 1 != 0)
        .map(reg_at)
}

/// `outs` is sorted by register and holds every register live out.
fn lookup(outs: &[(Reg, Value)], reg: Reg) -> Value {
    outs.binary_search_by_key(&reg, |&(r, _)| r)
        .map_or(NONE, |i| outs[i].1)
}

fn reverse_postorder(blocks: &[Block]) -> Vec<usize> {
    let mut seen = vec![false; blocks.len()];
    let mut post = Vec::with_capacity(blocks.len());
    let mut stack = vec![(0, 0)];
    seen[0] = true;
    while let Some(top) = stack.last_mut() {
        let (b, i) = *top;
        top.1 += 1;
        match blocks[b].exit.successors().get(i) {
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
    post
}

/// The blocks in reverse postorder from block 0, the layout the uniform lowering emits; empty
/// for a function without blocks.
///
/// Every exit target must already be inside the function: the caller checks P1 of the uniform
/// proof first.
pub(crate) fn block_order(f: &Function) -> Vec<usize> {
    if f.blocks.is_empty() {
        return Vec::new();
    }
    reverse_postorder(&f.blocks)
}

/// Recomputes every block's predecessors from the exits.
fn link(blocks: &mut [Block]) {
    for block in blocks.iter_mut() {
        block.preds.clear();
    }
    let successors: Vec<(usize, Vec<usize>)> = blocks
        .iter()
        .enumerate()
        .map(|(b, block)| (b, block.exit.successors()))
        .collect();
    for (b, targets) in successors {
        for s in targets {
            blocks[s].preds.push(b);
        }
    }
}

/// An edge to an earlier block in reverse postorder whose target does not dominate its source,
/// if any: there the control flow is irreducible. `index` is each block's position in `order`.
fn irreducible_edge(blocks: &[Block], order: &[usize], index: &[usize]) -> Option<(usize, usize)> {
    let &entry = order.first()?;
    let idom = idoms(blocks, order, index);
    for &b in order {
        for s in blocks[b].exit.successors() {
            if index[s] > index[b] {
                continue;
            }
            let mut d = b;
            while d != s && d != entry {
                d = idom[d];
            }
            if d != s {
                return Some((b, s));
            }
        }
    }
    None
}

/// An edge to an earlier block in reverse postorder whose target does not dominate its source,
/// if any: the control flow is irreducible there.
///
/// Every exit target must already be inside the function: the caller checks P1 of the uniform
/// proof first.
pub(crate) fn irreducible_edge_in(f: &Function) -> Option<(usize, usize)> {
    let order = block_order(f);
    let mut index = vec![usize::MAX; f.blocks.len()];
    for (i, &b) in order.iter().enumerate() {
        index[b] = i;
    }
    irreducible_edge(&f.blocks, &order, &index)
}

/// Each block's immediate dominator (the entry's is itself, unreachable blocks' `usize::MAX`);
/// `order` is reverse postorder, `index` each block's position in it.
fn idoms(blocks: &[Block], order: &[usize], index: &[usize]) -> Vec<usize> {
    let mut idom = vec![usize::MAX; blocks.len()];
    let Some(&entry) = order.first() else {
        return idom;
    };
    idom[entry] = entry;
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
        for &b in &order[1..] {
            let mut new = usize::MAX;
            for &q in blocks[b].preds.iter().filter(|&&q| idom[q] != usize::MAX) {
                new = if new == usize::MAX {
                    q
                } else {
                    intersect(&idom, q, new)
                };
            }
            if idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    idom
}

/// Node splitting, before SSA. While a loop is entered at several blocks (a compiler-rotated
/// loop whose peeled first test jumps into its body), the entry first in reverse postorder
/// stays the header, and another entry's outside predecessors move to a copy of everything that
/// entry reaches in the loop before the header. The copies run the same instructions, so
/// behaviour is unchanged.
fn split_irreducible(blocks: &mut Vec<Block>) -> Result<(), ShaderError> {
    let limit = 4 * blocks.len() + 64;
    loop {
        let order = reverse_postorder(blocks);
        let mut index = vec![usize::MAX; blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            index[b] = i;
        }
        let Some((from, _)) = irreducible_edge(blocks, &order, &index) else {
            return Ok(());
        };
        let found = multi_entry_loop(blocks, &vec![true; blocks.len()]);
        let Some((region, mut entries)) = found.filter(|_| blocks.len() < limit) else {
            return Err(ShaderError::Malformed {
                pc: blocks[from].pc,
                what: "irreducible control flow that block copying did not split",
            });
        };
        entries.sort_by_key(|&e| index[e]);
        let (header, entry) = (entries[0], entries[1]);

        // What `entry` reaches in the loop before the header, and its copies.
        let mut copy = vec![usize::MAX; blocks.len()];
        let mut copied = Vec::new();
        let mut stack = vec![entry];
        while let Some(b) = stack.pop() {
            if copy[b] != usize::MAX {
                continue;
            }
            copy[b] = blocks.len() + copied.len();
            copied.push(b);
            for s in blocks[b].exit.successors() {
                if region[s] && s != header {
                    stack.push(s);
                }
            }
        }
        let retarget = |exit: &mut Exit, to: &dyn Fn(usize) -> usize| match exit {
            Exit::Jump(s) => *s = to(*s),
            Exit::Branch { taken, not_taken } => {
                *taken = to(*taken);
                *not_taken = to(*not_taken);
            }
            Exit::End | Exit::Indirect => {}
        };
        for &b in &copied {
            let mut block = blocks[b].clone();
            retarget(&mut block.exit, &|s| {
                if copy[s] == usize::MAX { s } else { copy[s] }
            });
            blocks.push(block);
        }
        let outside: Vec<usize> = blocks[entry]
            .preds
            .iter()
            .copied()
            .filter(|&p| !region[p])
            .collect();
        for p in outside {
            retarget(&mut blocks[p].exit, &|s| {
                if s == entry { copy[entry] } else { s }
            });
        }
        link(blocks);
    }
}

/// A loop among the `inside` blocks entered at more than one block, with its entries. Loops
/// nested in a single-entry loop are searched with its header removed, so one is found whenever
/// the control flow is irreducible.
fn multi_entry_loop(blocks: &[Block], inside: &[bool]) -> Option<(Vec<bool>, Vec<usize>)> {
    let reach = |from: usize, forward: bool| {
        let mut seen = vec![false; blocks.len()];
        let mut stack = vec![from];
        while let Some(b) = stack.pop() {
            let next = if forward {
                blocks[b].exit.successors()
            } else {
                blocks[b].preds.clone()
            };
            for n in next {
                if inside[n] && !seen[n] {
                    seen[n] = true;
                    stack.push(n);
                }
            }
        }
        seen
    };
    let mut done = vec![false; blocks.len()];
    for v in (0..blocks.len()).filter(|&v| inside[v]) {
        if done[v] {
            continue;
        }
        // Blocks on a cycle through `v`; `v` itself only if there is one.
        let (ahead, behind) = (reach(v, true), reach(v, false));
        let region: Vec<bool> = ahead.iter().zip(&behind).map(|(a, b)| a & b).collect();
        if !region[v] {
            continue;
        }
        let members = (0..blocks.len()).filter(|&b| region[b]);
        for b in members.clone() {
            done[b] = true;
        }
        let entries: Vec<usize> = members
            .filter(|&b| blocks[b].preds.iter().any(|&p| !region[p]))
            .collect();
        match entries[..] {
            [] => {}
            [header] => {
                let mut nested = region;
                nested[header] = false;
                if let Some(found) = multi_entry_loop(blocks, &nested) {
                    return Some(found);
                }
            }
            _ => return Some((region, entries)),
        }
    }
    None
}

/// Registers live into and out of each block.
fn liveness(blocks: &[Block], order: &[usize]) -> (Vec<RegSet>, Vec<RegSet>) {
    let empty = [0; REGS.div_ceil(64)];
    let mut uses = vec![empty; blocks.len()];
    let mut defs = vec![empty; blocks.len()];
    for (b, block) in blocks.iter().enumerate() {
        for inst in &block.insts {
            for reg in inst.all_reads() {
                if !contains(&defs[b], reg) {
                    insert(&mut uses[b], reg);
                }
            }
            for &(reg, _) in &inst.writes {
                insert(&mut defs[b], reg);
            }
        }
    }
    let mut live_in = vec![empty; blocks.len()];
    let mut live_out = vec![empty; blocks.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order.iter().rev() {
            let mut out = empty;
            for s in blocks[b].exit.successors() {
                for (o, i) in out.iter_mut().zip(&live_in[s]) {
                    *o |= i;
                }
            }
            let mut inn = empty;
            for w in 0..inn.len() {
                inn[w] = uses[b][w] | out[w] & !defs[b][w];
            }
            if inn != live_in[b] || out != live_out[b] {
                (live_in[b], live_out[b]) = (inn, out);
                changed = true;
            }
        }
    }
    (live_in, live_out)
}

/// Phis are placed for every live register at every join; those whose arguments are all one
/// value (or the phi itself) are replaced by it.
fn remove_trivial_phis(blocks: &mut [Block], values: u32) {
    let mut replaced: Vec<Value> = (0..values).map(Value).collect();
    let find = |replaced: &[Value], mut v: Value| {
        while replaced[v.0 as usize] != v {
            v = replaced[v.0 as usize];
        }
        v
    };
    let mut changed = true;
    while changed {
        changed = false;
        for block in blocks.iter_mut() {
            block.phis.retain(|phi| {
                let mut only = None;
                for &a in &phi.args {
                    let a = find(&replaced, a);
                    if a == phi.value || Some(a) == only {
                        continue;
                    }
                    if only.is_some() {
                        return true;
                    }
                    only = Some(a);
                }
                let Some(v) = only else { return true };
                replaced[phi.value.0 as usize] = v;
                changed = true;
                false
            });
        }
    }
    for block in blocks {
        for phi in &mut block.phis {
            for a in &mut phi.args {
                *a = find(&replaced, *a);
            }
        }
        for inst in &mut block.insts {
            for pair in inst
                .reads
                .iter_mut()
                .chain(&mut inst.exec_mask)
                .chain(&mut inst.preserved)
            {
                pair.1 = find(&replaced, pair.1);
            }
        }
    }
}

/// Drops every block no path from the entry reaches, remapping the exits of the blocks that
/// remain, and relinks.
///
/// `without_skips` leaves the block a removed branch went to orphaned. Renaming would give it no
/// values — its reads would keep ids from before the rename, which `remove_trivial_phis` would
/// resolve through a table of the new values (out of bounds, or silently through another value) —
/// and a retained block that had it as a predecessor would take `NONE` as a phi argument. After
/// this the IR has only blocks the entry reaches, as the decoded CFG does.
fn retain_reachable(blocks: &mut Vec<Block>) {
    let mut reachable = vec![false; blocks.len()];
    reachable[0] = true;
    let mut stack = vec![0];
    while let Some(b) = stack.pop() {
        for s in blocks[b].exit.successors() {
            if !reachable[s] {
                reachable[s] = true;
                stack.push(s);
            }
        }
    }
    if reachable.iter().all(|&reached| reached) {
        return;
    }
    let mut remap = vec![usize::MAX; blocks.len()];
    let mut next = 0;
    for (b, &reached) in reachable.iter().enumerate() {
        if reached {
            remap[b] = next;
            next += 1;
        }
    }
    let mut kept: Vec<Block> = std::mem::take(blocks)
        .into_iter()
        .enumerate()
        .filter_map(|(b, block)| reachable[b].then_some(block))
        .collect();
    for block in &mut kept {
        match &mut block.exit {
            Exit::Jump(target) => *target = remap[*target],
            Exit::Branch { taken, not_taken } => {
                *taken = remap[*taken];
                *not_taken = remap[*not_taken];
            }
            Exit::End | Exit::Indirect => {}
        }
    }
    *blocks = kept;
    link(blocks);
}

/// Rename register reads and writes after changing edges in a reducible graph.
fn rename(mut blocks: Vec<Block>, wave64: bool, vgprs: u16) -> Function {
    retain_reachable(&mut blocks);
    let order = reverse_postorder(&blocks);
    let (live_in, live_out) = liveness(&blocks, &order);
    let mut values = 0u32;
    let mut new_value = || {
        values += 1;
        Value(values - 1)
    };
    let mut inputs = Vec::new();
    let mut outs: Vec<Vec<(Reg, Value)>> = vec![Vec::new(); blocks.len()];
    let mut current = [NONE; REGS];
    for &b in &order {
        current.fill(NONE);
        let block = &mut blocks[b];
        for reg in members(&live_in[b]) {
            current[index(reg)] = match block.preds[..] {
                [] => {
                    let v = new_value();
                    inputs.push((reg, v));
                    v
                }
                // A single predecessor comes earlier in reverse postorder.
                [p] => lookup(&outs[p], reg),
                _ => {
                    let value = new_value();
                    block.phis.push(Phi {
                        reg,
                        value,
                        args: Vec::new(),
                    });
                    value
                }
            };
        }
        for inst in &mut block.insts {
            for pair in inst
                .reads
                .iter_mut()
                .chain(&mut inst.exec_mask)
                .chain(&mut inst.preserved)
            {
                pair.1 = current[index(pair.0)];
            }
            for pair in &mut inst.writes {
                pair.1 = new_value();
                current[index(pair.0)] = pair.1;
            }
        }
        outs[b] = members(&live_out[b])
            .map(|reg| (reg, current[index(reg)]))
            .collect();
    }
    for block in &mut blocks {
        for phi in &mut block.phis {
            phi.args = block
                .preds
                .iter()
                .map(|&p| lookup(&outs[p], phi.reg))
                .collect();
        }
    }
    remove_trivial_phis(&mut blocks, values);
    Function {
        wave64,
        vgprs,
        blocks,
        inputs,
    }
}

/// The program without the branches that only skip a region when no lane is left for it: an
/// `s_cbranch_execz` whose target is where the skipped code ends up anyway (`if (c) { ... }`
/// with nothing else leaving the region). Every lane then walks the region with EXEC clear for
/// those that would have skipped it, which a console wave run as two host waves needs for the
/// barriers of its exchanges and LDS accesses.
///
/// The skipped region's scalar results must not reach the join: a branch is kept if the code
/// after it could see one (a scalar register or SCC the region changes and the join merges with
/// the value from before; EXEC aside, which is empty either way).
///
/// `deep` looks closer at what the code after the branch can see. A scalar the region moves
/// away and back is the value it copies, and so is a scalar phi whose arguments all come to one
/// value (a join of branches that left it alone); a join nothing reads shows no one the
/// difference (a restore of EXEC that the next one overwrites reads nothing); and the join may
/// have other ways in (an inner branch that ends together with an outer one). `None` if nothing
/// changes.
///
/// The structuring slice (C4) is this pass's caller; nothing in C3 uses it beyond its test.
#[allow(dead_code)]
pub(crate) fn without_skips(f: &Function, deep: bool) -> Option<Function> {
    let n = f.blocks.len();
    // Scalars moved from register to register are the value they copy.
    let mut copy: HashMap<Value, Value> = HashMap::new();
    // Values something reads, directly or through joins. A scalar operation none of whose
    // results is read reads nothing either.
    let mut live: HashSet<Value> = HashSet::new();
    let idle = |inst: &Inst, live: &HashSet<Value>| {
        let name = inst.name();
        is_scalar_alu(inst.instr.encoding)
            && !(name.starts_with("s_setpc")
                || name.starts_with("s_swappc")
                || name.starts_with("s_call")
                || name.starts_with("s_rfe")
                || name.starts_with("s_movrel")
                || name.starts_with("s_subvector"))
            && inst.writes.iter().all(|w| !live.contains(&w.1))
    };
    for block in &f.blocks {
        for inst in &block.insts {
            if matches!(inst.name(), "s_mov_b32" | "s_mov_b64")
                && inst.reads.len() == inst.writes.len()
                && inst
                    .reads
                    .iter()
                    .chain(&inst.writes)
                    .all(|(r, _)| matches!(r, Reg::S(_)))
            {
                copy.extend(inst.writes.iter().zip(&inst.reads).map(|(w, r)| (w.1, r.1)));
            }
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for block in &f.blocks {
            for inst in &block.insts {
                if !idle(inst, &live) {
                    for pair in inst
                        .reads
                        .iter()
                        .chain(&inst.exec_mask)
                        .chain(&inst.preserved)
                    {
                        changed |= live.insert(pair.1);
                    }
                }
            }
            for phi in &block.phis {
                if live.contains(&phi.value) {
                    for &a in &phi.args {
                        changed |= live.insert(a);
                    }
                }
            }
        }
    }
    if deep {
        copy_through_phis(f, &mut copy);
    }
    let root = |v: Value| {
        if deep { follow(&copy, v) } else { v }
    };
    // The region a skip of `b` to `target` leaves out, if it is a pure skip.
    let skipped = |b: usize, target: usize, first: usize| -> Option<Vec<bool>> {
        let mut inside = vec![false; n];
        let mut stack = vec![first];
        while let Some(x) = stack.pop() {
            if x == target || inside[x] {
                continue;
            }
            if x == b {
                return None; // a loop back to the branch
            }
            inside[x] = true;
            match f.blocks[x].exit {
                Exit::End | Exit::Indirect => return None,
                exit => stack.extend(exit.successors()),
            }
        }
        // entered only through the branch
        for x in (0..n).filter(|&x| inside[x]) {
            if f.blocks[x].preds.iter().any(|&q| q != b && !inside[q]) {
                return None;
            }
        }
        // the join sees no scalar the region changed
        let join = &f.blocks[target];
        for phi in &join.phis {
            let scalar = match phi.reg {
                Reg::S(c) => c != 126 && c != 127,
                Reg::Scc => true,
                Reg::V(_) => false,
            };
            // a join nothing reads shows no one the difference
            if !scalar || deep && !live.contains(&phi.value) {
                continue;
            }
            let before: Vec<Value> = join
                .preds
                .iter()
                .zip(&phi.args)
                .filter(|(q, _)| **q == b)
                .map(|(_, a)| root(*a))
                .collect();
            let within = join
                .preds
                .iter()
                .zip(&phi.args)
                .filter(|(q, _)| inside[**q])
                .map(|(_, a)| root(*a));
            if within.into_iter().any(|a| !before.contains(&a)) {
                return None;
            }
        }
        // Other ways into the join than the branch and the region change nothing in that: the
        // lanes that would have skipped arrive from the region instead, with the same scalars.
        if !deep && join.preds.iter().any(|&q| q != b && !inside[q]) {
            return None;
        }
        Some(inside)
    };
    let mut blocks = f.blocks.clone();
    let mut any = false;
    let branches: Vec<(usize, usize, usize)> = f
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(b, block)| match block.exit {
            Exit::Branch { taken, not_taken } => Some((b, taken, not_taken)),
            _ => None,
        })
        .collect();
    for (b, taken, not_taken) in branches {
        let next = early_out_continuation(f, b).or_else(|| {
            let skip = f.blocks[b]
                .insts
                .last()
                .is_some_and(|i| i.name() == "s_cbranch_execz");
            (skip && skipped(b, taken, not_taken).is_some()).then_some(not_taken)
        });
        if let Some(next) = next {
            blocks[b].insts.pop();
            blocks[b].exit = Exit::Jump(next);
            any = true;
        }
    }
    if !any {
        return None;
    }
    for block in &mut blocks {
        block.phis.clear();
    }
    link(&mut blocks);
    split_irreducible(&mut blocks).ok()?;
    Some(rename(blocks, f.wave64, f.vgprs))
}

/// Whether block `b` only ends the program.
fn ends_program(f: &Function, b: usize) -> bool {
    f.blocks[b].exit == Exit::End
        && f.blocks[b]
            .insts
            .iter()
            .all(|i| i.instr.encoding == Encoding::Sopp)
}

/// Whether block `b` is the far jump of a console branch whose target is too far for the
/// branch's 16-bit offset (`s_getpc_b64`, an address added to it, `s_setpc_b64`) to a block that
/// only ends the program. Code that does any work on the way stays what it is.
fn far_jump_to_end(f: &Function, b: usize) -> bool {
    let block = &f.blocks[b];
    matches!(block.exit, Exit::Jump(target) if ends_program(f, target))
        && block.insts.iter().all(|i| {
            matches!(
                i.name(),
                "s_getpc_b64" | "s_add_u32" | "s_addc_u32" | "s_setpc_b64"
            )
        })
}

/// Where the lanes that stay go when block `b` ends in an early-out: `s_cbranch_execz` to a
/// block that only ends the program, or `s_cbranch_execnz` whose other way is a far jump to
/// such a block (a program too long for the branch to reach its end). The branch is then left
/// out and the code goes on there.
fn early_out_continuation(f: &Function, b: usize) -> Option<usize> {
    let Exit::Branch { taken, not_taken } = f.blocks[b].exit else {
        return None;
    };
    match f.blocks[b].insts.last()?.name() {
        "s_cbranch_execz" if ends_program(f, taken) => Some(not_taken),
        "s_cbranch_execnz" if far_jump_to_end(f, not_taken) => Some(taken),
        _ => None,
    }
}

/// The value `v` is a copy of, followed to the end of `copy`'s chains.
fn follow(copy: &HashMap<Value, Value>, mut v: Value) -> Value {
    while let Some(&c) = copy.get(&v) {
        v = c;
    }
    v
}

/// The one value every argument of the scalar `phi` comes to (the phi's own value left aside,
/// as a loop's back edge brings it), if there is one.
fn single_source(copy: &HashMap<Value, Value>, phi: &Phi) -> Option<Value> {
    let mut one = None;
    for x in phi
        .args
        .iter()
        .map(|&a| follow(copy, a))
        .filter(|&x| x != phi.value)
    {
        if *one.get_or_insert(x) != x {
            return None;
        }
    }
    one
}

/// Adds to `copy` the scalar phis that pass one value through (a join of branches none of which
/// changed it, one after the other, as the console's compiler leaves them): such a phi is a copy
/// of that value. A phi that merges a real change is not. Repeats until no phi is added, for a
/// phi may pass through the ones before it.
fn copy_through_phis(f: &Function, copy: &mut HashMap<Value, Value>) {
    let mut added = true;
    while added {
        added = false;
        for phi in f.blocks.iter().flat_map(|b| &b.phis) {
            if copy.contains_key(&phi.value) || !matches!(phi.reg, Reg::S(_) | Reg::Scc) {
                continue;
            }
            if let Some(one) = single_source(copy, phi) {
                copy.insert(phi.value, one);
                added = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated::Opcode;
    use crate::isa::{Instr, decode_program, encode};

    fn built(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
        let mut instr = Instr::canonical(opcode);
        for (name, value) in fields {
            assert!(instr.fields.set(name, *value), "no field {name}");
        }
        instr
    }

    fn function(instrs: &[Instr], wave64: bool, vgprs: u16) -> Function {
        let mut code = Vec::new();
        for instr in instrs {
            code.extend(encode(instr));
        }
        let program =
            decode_program(&code).unwrap_or_else(|error| panic!("the program decodes: {error}"));
        super::build(&program, wave64, vgprs)
            .unwrap_or_else(|error| panic!("the program builds: {error}"))
    }

    fn s_mov_b32(dst: u8, src: u32) -> Instr {
        built(Opcode::SMovB32, &[("SDST", dst.into()), ("SSRC0", src)])
    }

    fn s_mov_b64(dst: u8, src: u32) -> Instr {
        built(Opcode::SMovB64, &[("SDST", dst.into()), ("SSRC0", src)])
    }

    fn v_mov_b32(vdst: u8, src: u32) -> Instr {
        built(Opcode::VMovB32, &[("VDST", vdst.into()), ("SRC0", src)])
    }

    /// `if (v0 < s0) { <body> } s6 = s20; <after>`: the shape VIctory's skip test builds, with
    /// the scalar in s6 saved in s20 and the EXEC mask in s[12:13].
    fn skip(body: &[Instr], after: &[Instr]) -> Function {
        let mut instrs = vec![
            s_mov_b32(20, 6), // s20 = s6
            built(
                Opcode::VCmpGtU32, // v_cmp_gt_u32 vcc, s0, v0
                &[("VDST", 106), ("SRC0", 0), ("SRC1", 257)],
            ),
            built(
                Opcode::SAndSaveexecB64, // s[12:13] = exec; exec &= vcc
                &[("SDST", 12), ("SSRC0", 106)],
            ),
            built(
                Opcode::SCbranchExecz, // past the body when no lane is left
                &[("SIMM16", body.len() as u32)],
            ),
        ];
        instrs.extend_from_slice(body);
        instrs.push(s_mov_b64(126, 12)); // exec = s[12:13]
        instrs.extend_from_slice(after);
        instrs.push(Instr::canonical(Opcode::SEndpgm));
        function(&instrs, true, 256)
    }

    fn skips(f: &Function) -> usize {
        f.blocks
            .iter()
            .filter(|b| {
                b.insts
                    .last()
                    .is_some_and(|i| i.instr.opcode == Opcode::SCbranchExecz)
            })
            .count()
    }

    #[test]
    fn a_skip_is_left_out_when_the_scalars_it_changes_come_back_or_are_not_read() {
        let set = s_mov_b32(6, 133); // s6 = 5
        let use_it = v_mov_b32(1, 6); // v1 = s6
        let back = s_mov_b32(6, 20); // s6 = s20
        let read = v_mov_b32(2, 6); // v2 = s6

        // s6 is changed in the body and read after the join: the branch stays.
        let kept = skip(&[set.clone(), use_it.clone()], std::slice::from_ref(&read));
        assert_eq!(skips(&kept), 1);
        assert!(without_skips(&kept, false).is_none());
        assert!(without_skips(&kept, true).is_none());

        // ... put back by a copy of what it held (as a scalar parked in a VGPR lane comes
        // back): every lane may walk the body.
        let restored = skip(
            &[set.clone(), use_it.clone(), back],
            std::slice::from_ref(&read),
        );
        assert!(without_skips(&restored, false).is_none());
        assert_eq!(skips(&without_skips(&restored, true).expect("left out")), 0);

        // ... or not read after the join at all.
        let unread = skip(&[set, use_it], &[]);
        assert_eq!(skips(&without_skips(&unread, false).expect("left out")), 0);
        assert_eq!(skips(&without_skips(&unread, true).expect("left out")), 0);

        // ... or read only by a restore of EXEC that nothing uses before the next one
        // (`exec = s[6:7]; exec = s[12:13]; v2 = s0`).
        let idle = skip(
            &[s_mov_b32(6, 133), v_mov_b32(1, 6)],
            &[s_mov_b64(126, 6), s_mov_b64(126, 12), v_mov_b32(2, 0)],
        );
        assert!(without_skips(&idle, false).is_none());
        assert_eq!(skips(&without_skips(&idle, true).expect("left out")), 0);
    }

    #[test]
    fn an_early_out_that_orphans_blocks_leaves_no_stale_values() {
        // `s_cbranch_execnz` over the far jump to an end block that the stay path also falls
        // through into: removing the branch orphans the far-jump block, which used to keep the
        // ids from before the rename (out of bounds in `remove_trivial_phis`) and leave the end
        // block with it as a predecessor (a `NONE` phi argument).
        let mut getpc = Instr::new(Opcode::SGetpcB64, Encoding::Sop1);
        assert!(getpc.fields.set("SDST", 8));
        let mut add = Instr::new(Opcode::SAddU32, Encoding::Sop2InstLiteral);
        assert!(add.fields.set("SDST", 8));
        assert!(add.fields.set("SSRC0", 8));
        assert!(add.fields.set("SSRC1", 0xff));
        // `s_getpc_b64` yields a byte address one dword on (dword 3); 20 bytes is five dwords,
        // so the far jump reaches dword 8.
        assert!(add.fields.set("LITERAL", 20));
        let mut addc = Instr::canonical(Opcode::SAddcU32);
        assert!(addc.fields.set("SDST", 9));
        assert!(addc.fields.set("SSRC0", 9));
        assert!(addc.fields.set("SSRC1", 128));
        let mut setpc = Instr::new(Opcode::SSetpcB64, Encoding::Sop1);
        assert!(setpc.fields.set("SSRC0", 8));

        let instrs = vec![
            built(Opcode::SCmpEqU32, &[("SSRC0", 0), ("SSRC1", 1)]),
            built(Opcode::SCbranchExecnz, &[("SIMM16", 5)]), // dword 7, the stay path
            getpc,
            add,
            addc,
            setpc,
            v_mov_b32(1, 0),                           // 7
            built(Opcode::SSendmsg, &[("SIMM16", 0)]), // 8, so the end has a live M0
            Instr::canonical(Opcode::SEndpgm),         // 9
        ];
        let f = function(&instrs, true, 256);
        assert_eq!(f.blocks.len(), 4, "entry, far jump, stay path, end");

        let reduced = without_skips(&f, false).expect("the early-out is left out");
        assert_eq!(reduced.blocks.len(), 3, "the far-jump block is dropped");
        for (index, block) in reduced.blocks.iter().enumerate().skip(1) {
            assert!(!block.preds.is_empty(), "block {index} has no predecessor");
        }
        assert!(values_are_defined(&reduced));
    }

    /// Whether every value the function reads is defined in it.
    fn values_are_defined(f: &Function) -> bool {
        let mut defined: Vec<u32> = f.inputs.iter().map(|(_, value)| value.0).collect();
        for block in &f.blocks {
            for phi in &block.phis {
                defined.push(phi.value.0);
            }
            for inst in &block.insts {
                for (_, value) in &inst.writes {
                    defined.push(value.0);
                }
            }
        }
        let reads = f.blocks.iter().flat_map(|block| {
            block
                .phis
                .iter()
                .flat_map(|phi| phi.args.iter().map(|value| value.0))
                .chain(block.insts.iter().flat_map(|inst| {
                    inst.reads
                        .iter()
                        .chain(&inst.exec_mask)
                        .chain(&inst.preserved)
                        .map(|(_, value)| value.0)
                }))
        });
        reads.into_iter().all(|value| defined.contains(&value))
    }
}
