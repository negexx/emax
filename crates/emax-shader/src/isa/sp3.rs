// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/gfx10/sp3.rs @ 4c60466140f4. Changes: adapted to emax's `Instr`/`Fields`/`Operand` against the generated AMD-XML tables, dword program counters, wave64 lane-mask spelling and a marked form where an operand has no name; the operand-width tables are crate-visible so the IR spans the same dwords, and `disassemble_at` gives a branch label in the instruction's own coordinates.

//! Instruction text in AMD's SP3 assembly syntax, for diagnostics and snapshots.
//!
//! [`disassemble`] renders one instruction; [`disassemble_program`] renders a decoded program,
//! one `pc: mnemonic operands` line per instruction. Branch targets are `label_<byte offset>`
//! from the program's start; a backward target is its 64-bit two's-complement hex, which is
//! how VIctory formats a negative offset and is kept so the text matches its snapshots.
//!
//! Three departures from VIctory's text:
//! - The disassembler has no wave-size argument, so a lane mask (VCC, EXEC, a compare result)
//!   is written the 64-bit way (`vcc`, `exec`, `s[6:7]`): the compiler targets wave64 (ADR
//!   0004) and wave32's `vcc_lo`/`s6` would be a claim the caller did not make.
//! - Program counters are dwords, as in [`Instr`]; a branch label is still a byte offset, which
//!   is what SP3 assembly names.
//! - An operand code the tables or [`Operand`] do not name is printed in a marked form
//!   (`<src 230>`) instead of panicking, because this text goes into diagnostics.
//!
//! Two behaviours that look like slips and are not:
//! - SCRATCH takes no VGPR address when its `SADDR` is not null: the SGPR is the base, so the
//!   address operand is written `off` (VIctory's rule; `scratch_load_dword v1, off, s0`).
//! - A modifier field an encoding does not declare is read as zero, not marked: only operand
//!   fields go through the `<FIELD>`/`<src N>` markers, so `clamp`, `offset`, `format` and the
//!   DPP/SDWA bits are silent when absent (VIctory reads raw bits and behaves the same).
//!
//! The operand-width tables at the end of the file are crate-visible: the IR's register effects
//! must span exactly the dwords this printer names, so both read one table.

use std::fmt::Write as _;

use super::{Fields, Instr, Operand, Program, scalar_operand, source_operand};
use crate::generated::Encoding;

/// The instruction in SP3 syntax, e.g. `v_add_f32 v1, 0.5, v8`.
///
/// A branch's label is relative to a program start at dword 0; use [`disassemble_at`] for a
/// label in an instruction's own coordinates, or [`disassemble_program`] for a whole program.
pub fn disassemble(instr: &Instr) -> String {
    text(instr, 0)
}

/// The instruction at dword `pc` in SP3 syntax, so a branch's label is in the program's own
/// coordinates.
pub fn disassemble_at(instr: &Instr, pc: usize) -> String {
    text(instr, pc)
}

/// One line per instruction, each prefixed with its dword program counter and the operand text
/// of [`disassemble`].
pub fn disassemble_program(program: &Program) -> String {
    let mut out = String::new();
    for (index, (pc, instr)) in program.instrs.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{pc}: {}", text(instr, *pc));
    }
    out
}

fn text(instr: &Instr, pc: usize) -> String {
    let name = instr.opcode.mnemonic();
    let ops = operands(instr, pc);
    if ops.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {ops}")
    }
}

fn operands(instr: &Instr, pc: usize) -> String {
    match instr.encoding {
        Encoding::Sop1
        | Encoding::Sop1InstLiteral
        | Encoding::Sop2
        | Encoding::Sop2InstLiteral
        | Encoding::Sopc
        | Encoding::SopcInstLiteral => sop(instr),
        Encoding::Sopk | Encoding::SopkInstLiteral => sopk(instr, pc),
        Encoding::Sopp => sopp(instr, pc),
        Encoding::Smem => smem(instr),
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
        | Encoding::Vop3pInstLiteral => valu(instr),
        Encoding::Vintrp => vintrp(instr),
        Encoding::Ds => ds(instr),
        Encoding::Mubuf | Encoding::Mtbuf => buffer(instr),
        Encoding::Mimg | Encoding::MimgNsa1 | Encoding::MimgNsa2 | Encoding::MimgNsa3 => {
            image(instr)
        }
        Encoding::Exp => exp(instr),
        Encoding::Flat | Encoding::FlatGlbl | Encoding::FlatScratch => flat(instr),
    }
}

// ---------------------------------------------------------------------------------------------
// Operands
// ---------------------------------------------------------------------------------------------

/// The text of the scalar operand whose code is stored in field `name`.
fn scalar_text(fields: &Fields, name: &'static str, dwords: u8) -> String {
    match fields.get(name) {
        Some(code) => code_text(code, dwords),
        None => missing(name),
    }
}

/// The text of a scalar operand code, `dwords` long.
fn code_text(code: u32, dwords: u8) -> String {
    match scalar_operand(code) {
        Some(operand) => register_text(operand, dwords),
        None => constant_text(code),
    }
}

/// The text of the 9-bit VALU source operand stored in field `name`, substituting the
/// instruction's literal for the literal marker.
fn source_text(fields: &Fields, name: &'static str, dwords: u8) -> String {
    match fields.get(name) {
        Some(code) => code_source_text(code, dwords, fields.literal().unwrap_or(0)),
        None => missing(name),
    }
}

fn code_source_text(code: u32, dwords: u8, literal: u32) -> String {
    match source_operand(code, literal) {
        Some(operand) => register_text(operand, dwords),
        None => constant_text(code),
    }
}

/// The text of the VGPR operand stored in field `name`.
fn vector_text(fields: &Fields, name: &'static str, dwords: u8) -> String {
    match fields.vector(name) {
        Some(operand) => register_text(operand, dwords),
        None => missing(name),
    }
}

/// The text of a scalar operand field whose value is a register *pair base divided by* `scale`
/// (`SRSRC`, `SBASE`, `SSAMP`).
fn scaled_scalar_text(fields: &Fields, name: &'static str, scale: u32, dwords: u8) -> String {
    match fields.get(name) {
        Some(code) => code_text(code * scale, dwords),
        None => missing(name),
    }
}

fn missing(name: &str) -> String {
    format!("<{name}>")
}

/// A source code [`Operand`] does not name, or one no table gives.
fn constant_text(code: u32) -> String {
    match code {
        235 => "src_shared_base".to_owned(),
        236 => "src_shared_limit".to_owned(),
        237 => "src_private_base".to_owned(),
        238 => "src_private_limit".to_owned(),
        239 => "src_pops_exiting_wave_id".to_owned(),
        254 => "src_lds_direct".to_owned(),
        _ => format!("<src {code}>"),
    }
}

/// The text of an operand, with the number of dwords a register range spans.
fn register_text(operand: Operand, dwords: u8) -> String {
    let last = |first: u8| u16::from(first) + u16::from(dwords) - 1;
    match operand {
        Operand::Sgpr(code) if dwords > 1 => format!("s[{code}:{}]", last(code)),
        Operand::Ttmp(index) if dwords > 1 => format!("ttmp[{index}:{}]", last(index)),
        Operand::Vgpr(reg) if dwords > 1 => format!("v[{reg}:{}]", last(reg)),
        Operand::Vcc if dwords > 1 => "vcc".to_owned(),
        Operand::Exec if dwords > 1 => "exec".to_owned(),
        _ => single_register(operand),
    }
}

fn single_register(operand: Operand) -> String {
    match operand {
        Operand::Sgpr(code) => format!("s{code}"),
        Operand::Vgpr(reg) => format!("v{reg}"),
        Operand::Ttmp(index) => format!("ttmp{index}"),
        Operand::Vcc => "vcc_lo".to_owned(),
        Operand::VccHi => "vcc_hi".to_owned(),
        Operand::VccZ => "src_vccz".to_owned(),
        Operand::Exec => "exec_lo".to_owned(),
        Operand::ExecHi => "exec_hi".to_owned(),
        Operand::ExecZ => "src_execz".to_owned(),
        Operand::Scc => "src_scc".to_owned(),
        Operand::M0 => "m0".to_owned(),
        Operand::Null => "null".to_owned(),
        Operand::Inline(value) => value.to_string(),
        Operand::InlineF32(value) => format!("{value:?}"),
        Operand::Literal(value) => format!("lit(0x{value:08x})"),
    }
}

/// The instruction's inline literal in SP3's `lit(0x…)` form.
fn literal_text(fields: &Fields) -> String {
    match fields.literal() {
        Some(value) => format!("lit(0x{value:08x})"),
        None => "<literal>".to_owned(),
    }
}

fn attr_text(index: u8, chan: u8) -> String {
    let channel = ['x', 'y', 'z', 'w'][usize::from(chan & 3)];
    format!("attr{index}.{channel}")
}

fn bit(fields: &Fields, name: &str) -> bool {
    fields.get(name).is_some_and(|value| value & 1 == 1)
}

fn suffix(out: &mut String, text: &str) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(text);
}

fn sign_extend(value: u32, width: u32) -> i32 {
    let shift = 32 - width;
    ((value << shift) as i32) >> shift
}

// ---------------------------------------------------------------------------------------------
// Scalar encodings
// ---------------------------------------------------------------------------------------------

/// SOP1, SOP2 and SOPC: a destination and one or two scalar sources, both 8-bit codes.
fn sop(instr: &Instr) -> String {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (dst_dwords, src_dwords) = salu_dwords(name);
    let mut regs = Vec::new();
    match instr.encoding {
        Encoding::Sop2 | Encoding::Sop2InstLiteral => {
            regs.push(scalar_text(fields, "SDST", dst_dwords));
            regs.push(source_text(fields, "SSRC0", src_dwords[0]));
            regs.push(source_text(fields, "SSRC1", src_dwords[1]));
        }
        Encoding::Sopc | Encoding::SopcInstLiteral => {
            regs.push(source_text(fields, "SSRC0", src_dwords[0]));
            regs.push(source_text(fields, "SSRC1", src_dwords[1]));
        }
        _ => match name {
            "s_getpc_b64" => regs.push(scalar_text(fields, "SDST", dst_dwords)),
            "s_setpc_b64" | "s_rfe_b64" => regs.push(source_text(fields, "SSRC0", src_dwords[0])),
            _ => {
                regs.push(scalar_text(fields, "SDST", dst_dwords));
                regs.push(source_text(fields, "SSRC0", src_dwords[0]));
            }
        },
    }
    regs.join(", ")
}

/// SOPK: a destination or source plus a 16-bit immediate; `s_setreg_imm32_b32` carries its
/// immediate as a literal, and `s_call_b64`'s immediate is a branch offset.
fn sopk(instr: &Instr, pc: usize) -> String {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let imm = fields.get("SIMM16").unwrap_or(0) as u16;
    let dst_dwords = 1 + u8::from(name == "s_call_b64");
    let sdst = scalar_text(fields, "SDST", dst_dwords);
    let (dst, src) = match name {
        "s_setreg_imm32_b32" => (None, vec![literal_text(fields)]),
        "s_version" => (None, Vec::new()),
        n if n.starts_with("s_cmpk_") || n.starts_with("s_waitcnt_") || n == "s_setreg_b32" => {
            (None, vec![sdst])
        }
        _ => (Some(sdst), Vec::new()),
    };
    let regs = dst.into_iter().chain(src).collect::<Vec<_>>().join(", ");
    match name {
        "s_getreg_b32" => format!("{regs}, {}", hwreg(imm)),
        "s_setreg_b32" | "s_setreg_imm32_b32" => format!("{}, {regs}", hwreg(imm)),
        "s_call_b64" => format!("{regs}, {}", label(instr, pc, imm)),
        _ if regs.is_empty() => format!("0x{imm:04x}"),
        _ => format!("{regs}, 0x{imm:04x}"),
    }
}

/// SOPP: a 16-bit immediate that is a branch offset, a wait count, a message or a raw value.
fn sopp(instr: &Instr, pc: usize) -> String {
    let imm = instr.fields.get("SIMM16").unwrap_or(0) as u16;
    match instr.opcode.mnemonic() {
        "s_endpgm"
        | "s_barrier"
        | "s_code_end"
        | "s_endpgm_saved"
        | "s_endpgm_ordered_ps_done"
        | "s_wakeup"
        | "s_icache_inv"
        | "s_ttracedata" => String::new(),
        "s_branch" => label(instr, pc, imm),
        name if name.starts_with("s_cbranch_") => label(instr, pc, imm),
        "s_waitcnt" => waitcnt(imm),
        "s_sendmsg" | "s_sendmsghalt" => sendmsg(imm),
        _ => format!("0x{imm:04x}"),
    }
}

/// The branch target as SP3 writes it: a byte offset from the program's start, so the branch's
/// own dword pc becomes a byte offset and its immediate is in dwords.
fn label(instr: &Instr, pc: usize, imm: u16) -> String {
    let target = 4 * (pc as i64 + i64::from(instr.len)) + 4 * i64::from(imm as i16);
    format!("label_{target:04X}")
}

fn hwreg(imm: u16) -> String {
    let (id, offset, size) = (imm & 0x3f, imm >> 6 & 0x1f, (imm >> 11 & 0x1f) + 1);
    let name = match id {
        1 => "HW_REG_MODE".to_owned(),
        20 => "HW_REG_SHADER_FLAT_SCRATCH_LO".to_owned(),
        21 => "HW_REG_SHADER_FLAT_SCRATCH_HI".to_owned(),
        25 => "HW_REG_POPS_PACKER".to_owned(),
        _ => id.to_string(),
    };
    if offset == 0 && size == 32 {
        format!("hwreg({name})")
    } else {
        format!("hwreg({name}, {offset}, {size})")
    }
}

fn waitcnt(imm: u16) -> String {
    let vm = imm & 0xf | (imm >> 14) << 4;
    let exp = imm >> 4 & 7;
    let lgkm = imm >> 8 & 0x3f;
    let mut parts = Vec::new();
    if vm != 0x3f {
        parts.push(format!("vmcnt({vm})"));
    }
    if exp != 7 {
        parts.push(format!("expcnt({exp})"));
    }
    if lgkm != 0x3f {
        parts.push(format!("lgkmcnt({lgkm})"));
    }
    if matches!(parts.len(), 0 | 3) {
        return format!("0x{imm:04x}");
    }
    parts.join(" & ")
}

fn sendmsg(imm: u16) -> String {
    let (msg, op, stream) = (imm & 0xf, imm >> 4 & 7, imm >> 8 & 3);
    let msg_name = match msg {
        2 => "MSG_GS".to_owned(),
        3 => "MSG_GS_DONE".to_owned(),
        7 => "MSG_ORDERED_PS_DONE".to_owned(),
        9 => "MSG_GS_ALLOC_REQ".to_owned(),
        _ => msg.to_string(),
    };
    let op_name = ["GS_OP_NOP", "GS_OP_CUT", "GS_OP_EMIT", "GS_OP_EMIT_CUT"]
        .get(usize::from(op))
        .map_or_else(|| op.to_string(), |name| name.to_string());
    if msg == 3 && op == 0 {
        format!("sendmsg({msg_name}, {op_name})")
    } else {
        format!("sendmsg({msg_name}, {op_name}, {stream})")
    }
}

// ---------------------------------------------------------------------------------------------
// Memory encodings
// ---------------------------------------------------------------------------------------------

/// SMEM: scalar load/store of up to 16 dwords.
fn smem(instr: &Instr) -> String {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let mut out = String::new();
    if let Some(data_dwords) = smem_data_dwords(name) {
        let data = scalar_text(fields, "SDATA", data_dwords);
        let base_dwords = 2 + 2 * u8::from(name.starts_with("s_buffer_"));
        let base = scaled_scalar_text(fields, "SBASE", 2, base_dwords);
        let offset = sign_extend(fields.get("OFFSET").unwrap_or(0), 21);
        let soffset = scalar_text(fields, "SOFFSET", 1);
        let off = if fields.get("SOFFSET") == Some(125) {
            if offset == 0 {
                soffset
            } else {
                format!("0x{:06x}", offset & 0x1f_ffff)
            }
        } else if offset == 0 {
            soffset
        } else {
            format!("{soffset} offset:0x{:06x}", offset & 0x1f_ffff)
        };
        out = format!("{data}, {base}, {off}");
    }
    let cache = cache_of(fields);
    cache_flags(&mut out, cache, false);
    out
}

/// The dwords SMEM's opcode loads or stores, `None` when it has no data operand.
pub(crate) fn smem_data_dwords(name: &str) -> Option<u8> {
    match name {
        "s_gl1_inv" | "s_dcache_inv" | "s_dcache_wb" => None,
        n if n.starts_with("s_dcache_discard") => None,
        "s_memtime" | "s_memrealtime" => Some(2),
        _ => Some(data_dwords(name)),
    }
}

/// MUBUF and MTBUF: a VGPR data range, an address, a 4-dword descriptor and a scalar offset.
fn buffer(instr: &Instr) -> String {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let offen = bit(fields, "OFFEN");
    let idxen = bit(fields, "IDXEN");
    let tfe = bit(fields, "TFE");
    let mut out = String::new();
    if !name.ends_with("_inv") {
        let data = vector_text(fields, "VDATA", data_dwords(name) + u8::from(tfe));
        let addr = vector_text(fields, "VADDR", 1 + u8::from(offen && idxen));
        let rsrc = scaled_scalar_text(fields, "SRSRC", 4, 4);
        let soffset = scalar_text(fields, "SOFFSET", 1);
        out = format!("{data}, {addr}, {rsrc}, {soffset}");
        if idxen {
            suffix(&mut out, "idxen");
        }
        if offen {
            suffix(&mut out, "offen");
        }
        let offset = fields.get("OFFSET").unwrap_or(0);
        if offset != 0 {
            let _ = write!(out, " offset:{offset}");
        }
        if instr.encoding == Encoding::Mtbuf {
            let format = fields.get("FORMAT").unwrap_or(0) as u8;
            let _ = write!(out, " format:[{}]", buffer_format(format));
        }
    }
    let cache = cache_of(fields);
    cache_flags(&mut out, cache, false);
    if bit(fields, "LDS") {
        suffix(&mut out, "lds");
    }
    if tfe {
        suffix(&mut out, "tfe");
    }
    out
}

/// MIMG, with the NSA forms listing one VGPR per address.
fn image(instr: &Instr) -> String {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let dim = fields.get("DIM").unwrap_or(0) as u8;
    let dmask = fields.get("DMASK").unwrap_or(0) as u8;
    let a16 = bit(fields, "A16");
    let d16 = bit(fields, "D16");
    let r128 = bit(fields, "R128");
    let tfe = bit(fields, "TFE");
    let lwe = bit(fields, "LWE");
    let mut data_dwords = if name.starts_with("image_gather4") {
        4
    } else {
        dmask.count_ones().max(1) as u8
    };
    if d16 {
        data_dwords = data_dwords.div_ceil(2);
    }
    let data = vector_text(fields, "VDATA", data_dwords + u8::from(tfe || lwe));
    let count = image_addr_dwords(name, dim, a16);
    let addr = if fields.get("NSA").unwrap_or(0) == 0 {
        vector_text(fields, "VADDR", count)
    } else {
        let addresses: Vec<String> = (0..usize::from(count))
            .map(|index| {
                let field = IMAGE_ADDRESSES.get(index).copied().unwrap_or("VADDR");
                vector_text(fields, field, 1)
            })
            .collect();
        format!("[{}]", addresses.join(","))
    };
    let rsrc = scaled_scalar_text(fields, "SRSRC", 4, if r128 { 4 } else { 8 });
    let sampled = ["image_sample", "image_gather4", "image_get_lod"]
        .iter()
        .any(|prefix| name.starts_with(prefix));
    let mut out = match sampled.then(|| scaled_scalar_text(fields, "SSAMP", 4, 4)) {
        Some(sampler) => format!("{data}, {addr}, {rsrc}, {sampler}"),
        None => format!("{data}, {addr}, {rsrc}"),
    };
    if dmask != 1 {
        let _ = write!(out, " dmask:0x{dmask:x}");
    }
    let _ = write!(out, " dim:SQ_RSRC_IMG_{}", IMAGE_DIMS[usize::from(dim & 7)]);
    for (on, text) in [(r128, "r128"), (bit(fields, "UNORM"), "unorm")] {
        if on {
            suffix(&mut out, text);
        }
    }
    let cache = cache_of(fields);
    cache_flags(&mut out, cache, true);
    for (on, text) in [(a16, "a16"), (d16, "d16"), (tfe, "tfe"), (lwe, "lwe")] {
        if on {
            suffix(&mut out, text);
        }
    }
    out
}

const IMAGE_DIMS: [&str; 8] = [
    "1D",
    "2D",
    "3D",
    "CUBE",
    "1D_ARRAY",
    "2D_ARRAY",
    "2D_MSAA",
    "2D_MSAA_ARRAY",
];

/// The address VGPR fields in NSA order; the first is the packed form's base register.
pub(crate) const IMAGE_ADDRESSES: [&str; 13] = [
    "VADDR", "VADDRA", "VADDRB", "VADDRC", "VADDRD", "VADDRE", "VADDRF", "VADDRG", "VADDRH",
    "VADDRI", "VADDRJ", "VADDRK", "VADDRL",
];

/// FLAT, GLOBAL and SCRATCH: a VGPR address, optional VGPR data and an SGPR base.
///
/// FLAT's SGPR base is not printed — VIctory prints it only for GLOBAL and SCRATCH, and LLVM's
/// GFX10 assembly omits it too (`flat_load_dword v5, v[1:2]`) — but the hardware adds
/// `s[saddr:saddr+1]`, so the IR reads it as an operand.
fn flat(instr: &Instr) -> String {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let encoding = instr.encoding;
    let glc = bit(fields, "GLC");
    let n = data_dwords(name);
    let load = name.contains("_load_");
    let atomic = name.contains("_atomic_");
    let saddr_code = fields.get("SADDR").unwrap_or(0);
    let addr = match encoding {
        Encoding::Flat => Some(vector_text(fields, "ADDR", 2)),
        Encoding::FlatGlbl => Some(vector_text(fields, "ADDR", 1 + u8::from(saddr_code == 125))),
        _ => (saddr_code == 125).then(|| vector_text(fields, "ADDR", 1)),
    };
    let ret = if atomic && name.contains("cmpswap") {
        n / 2
    } else {
        n
    };
    let mut ops: Vec<String> = Vec::new();
    if load || atomic && glc {
        ops.push(vector_text(fields, "VDST", ret));
    }
    ops.push(addr.unwrap_or_else(|| "off".to_owned()));
    if !load {
        ops.push(vector_text(fields, "DATA", n));
    }
    if encoding != Encoding::Flat {
        let saddr_dwords = 1 + u8::from(encoding == Encoding::FlatGlbl);
        ops.push(scalar_text(fields, "SADDR", saddr_dwords));
    }
    let mut out = ops.join(", ");
    let offset = sign_extend(fields.get("OFFSET").unwrap_or(0), 12);
    if offset != 0 {
        let _ = write!(out, " inst_offset:{offset}");
    }
    let cache = cache_of(fields);
    cache_flags(&mut out, cache, false);
    if bit(fields, "LDS") {
        suffix(&mut out, "lds");
    }
    out
}

/// DS: LDS exchanges, with `offset0`/`offset1` on the two-address forms.
fn ds(instr: &Instr) -> String {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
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
    let mut ops = Vec::new();
    if returns {
        ops.push(vector_text(fields, "VDST", ty * (1 + u8::from(pair))));
    }
    if !no_addr {
        ops.push(vector_text(fields, "ADDR", 1));
    }
    for name in ["DATA0", "DATA1"].into_iter().take(usize::from(data_count)) {
        ops.push(vector_text(fields, name, ty));
    }
    let mut out = ops.join(", ");
    if pair {
        let offset0 = fields.get("OFFSET0").unwrap_or(0);
        let offset1 = fields.get("OFFSET1").unwrap_or(0);
        if offset0 != 0 {
            let _ = write!(out, " offset0:{offset0}");
        }
        if offset1 != 0 {
            let _ = write!(out, " offset1:{offset1}");
        }
    } else {
        let offset = (fields.get("OFFSET1").unwrap_or(0) << 8) | fields.get("OFFSET0").unwrap_or(0);
        if offset != 0 {
            let _ = write!(out, " offset:{offset}");
        }
    }
    if bit(fields, "GDS") {
        suffix(&mut out, "gds");
    }
    out
}

/// EXP: one export target and up to four channels, `off` where a channel is disabled.
fn exp(instr: &Instr) -> String {
    let fields = &instr.fields;
    let compr = bit(fields, "COMPR");
    let target = fields.get("TGT").unwrap_or(0) as u8;
    let target = match target {
        0..=7 => format!("mrt{target}"),
        8 => "mrtz".to_owned(),
        9 => "null".to_owned(),
        12..=15 => format!("pos{}", target - 12),
        20 => "prim".to_owned(),
        32..=63 => format!("param{}", target - 32),
        _ => format!("<target {target}>"),
    };
    let en = fields.get("EN").unwrap_or(0);
    let mut ops = vec![target];
    for index in 0..4u32 {
        let slot = if compr { index / 2 } else { index };
        let source = EXPORT_SOURCES
            .get(slot as usize)
            .copied()
            .unwrap_or("VSRC0");
        ops.push(if en >> index & 1 == 1 {
            vector_text(fields, source, 1)
        } else {
            "off".to_owned()
        });
    }
    let mut out = ops.join(", ");
    for (on, text) in [
        (bit(fields, "DONE"), "done"),
        (compr, "compr"),
        (bit(fields, "VM"), "vm"),
    ] {
        if on {
            suffix(&mut out, text);
        }
    }
    out
}

const EXPORT_SOURCES: [&str; 4] = ["VSRC0", "VSRC1", "VSRC2", "VSRC3"];

/// VINTRP: `v_interp_mov_f32` names its parameter, the others read an i/j VGPR.
fn vintrp(instr: &Instr) -> String {
    let fields = &instr.fields;
    let dst = vector_text(fields, "VDST", 1);
    let src = if instr.opcode.mnemonic() == "v_interp_mov_f32" {
        let parameter = fields.get("VSRC").unwrap_or(0) as usize;
        ["p10", "p20", "p0"]
            .get(parameter)
            .map_or_else(|| "p?".to_owned(), |name| (*name).to_owned())
    } else {
        vector_text(fields, "VSRC", 1)
    };
    let attr = attr_text(
        fields.get("ATTR").unwrap_or(0) as u8,
        fields.get("ATTRCHAN").unwrap_or(0) as u8,
    );
    format!("{dst}, {src}, {attr}")
}

// ---------------------------------------------------------------------------------------------
// VALU
// ---------------------------------------------------------------------------------------------

/// The VALU operand fields, before the source modifiers are applied to their text.
#[derive(Default)]
struct Valu {
    dst: Option<String>,
    carry: Option<String>,
    src: Vec<String>,
    /// VOP3 interpolation: the attribute operand selects the upper f16 half.
    src0_high: bool,
    neg: u8,
    abs: u8,
    neg_hi: u8,
    opsel: u8,
    opsel_hi: u8,
    clamp: bool,
    omod: u8,
    sdwa: Option<Sdwa>,
    dpp: Option<Dpp>,
}

#[derive(Clone, Copy)]
struct Sdwa {
    dst_sel: u8,
    dst_unused: u8,
    src_sel: [u8; 2],
    sext: u8,
}

enum Dpp {
    Row {
        ctrl: u16,
        row_mask: u8,
        bank_mask: u8,
        bound_ctrl: bool,
        fi: bool,
    },
    Lanes {
        sel: u32,
        fi: bool,
    },
}

/// The wave64 lane-mask width, for every mask operand.
const LANES: u8 = 2;

fn valu(instr: &Instr) -> String {
    let v = read_valu(instr);
    let name = instr.opcode.mnemonic();
    let bit = |mask: u8, index: usize| mask >> index & 1 != 0;
    let mix = name.starts_with("v_fma_mix");
    let permlane = name.starts_with("v_permlane");
    let vop3p = matches!(instr.encoding, Encoding::Vop3p | Encoding::Vop3pInstLiteral);
    let source = |index: usize| {
        let mut text = v.src[index].clone();
        if let Some(sdwa) = v.sdwa
            && bit(sdwa.sext, index)
        {
            text = format!("sext({text})");
        }
        if vop3p {
            if mix {
                if bit(v.opsel_hi, index) {
                    text = format!(
                        "{}({text})",
                        if bit(v.opsel, index) {
                            "sel_hi"
                        } else {
                            "sel_lo"
                        }
                    );
                }
                if bit(v.neg_hi, index) {
                    text = format!("abs({text})");
                }
                if bit(v.neg, index) {
                    text = format!("-{text}");
                }
            } else {
                if bit(v.neg, index) && bit(v.neg_hi, index) {
                    text = format!("-{text}");
                }
                match (bit(v.opsel, index), bit(v.opsel_hi, index)) {
                    (false, true) => {}
                    (false, false) => text = format!("sel_lo({text})"),
                    (true, true) => text = format!("sel_hi({text})"),
                    (true, false) => text = format!("sel_hi_lo({text})"),
                }
            }
        } else {
            if bit(v.abs, index) {
                text = format!("abs({text})");
            }
            if bit(v.neg, index) {
                text = format!("-{text}");
            }
            // `v_permlane*`: the opsel bits are fi and bound_ctrl.
            if bit(v.opsel, index) && !permlane {
                text = format!("sel_hi({text})");
            }
        }
        text
    };
    let mut ops: Vec<String> = v
        .dst
        .iter()
        .cloned()
        .chain(v.carry.iter().cloned())
        .collect();
    let mut order: Vec<usize> = (0..v.src.len()).collect();
    if name.starts_with("v_interp_") && order.len() > 1 {
        // dst, i/j, attribute, then the p1 result for p2.
        order.swap(0, 1);
    }
    ops.extend(order.into_iter().map(source));
    let mut out = ops.join(", ");
    if v.src0_high {
        suffix(&mut out, "high");
    }
    let omod = ["", "mul:2", "mul:4", "div:2"][usize::from(v.omod & 3)];
    if permlane {
        if v.opsel & 1 != 0 {
            suffix(&mut out, "fi:1");
        }
        if v.opsel & 2 != 0 {
            suffix(&mut out, "bound_ctrl:1");
        }
    }
    if let Some(sdwa) = v.sdwa {
        if v.clamp {
            suffix(&mut out, "clamp");
        }
        if !omod.is_empty() {
            suffix(&mut out, omod);
        }
        const SELECTS: [&str; 8] = [
            "BYTE_0", "BYTE_1", "BYTE_2", "BYTE_3", "WORD_0", "WORD_1", "DWORD", "?",
        ];
        if sdwa.dst_sel != 6 {
            suffix(
                &mut out,
                &format!("dst_sel:{}", SELECTS[usize::from(sdwa.dst_sel & 7)]),
            );
        }
        if sdwa.dst_unused != 0 {
            const UNUSED: [&str; 4] = ["UNUSED_PAD", "UNUSED_SEXT", "UNUSED_PRESERVE", "?"];
            suffix(
                &mut out,
                &format!("dst_unused:{}", UNUSED[usize::from(sdwa.dst_unused & 3)]),
            );
        }
        for (index, select) in sdwa.src_sel.iter().enumerate().take(v.src.len().min(2)) {
            if *select != 6 {
                suffix(
                    &mut out,
                    &format!("src{index}_sel:{}", SELECTS[usize::from(select & 7)]),
                );
            }
        }
    } else {
        if !omod.is_empty() {
            suffix(&mut out, omod);
        }
        if v.clamp {
            suffix(&mut out, "clamp");
        }
    }
    match v.dpp {
        Some(Dpp::Row {
            ctrl,
            row_mask,
            bank_mask,
            bound_ctrl,
            fi,
        }) => {
            let text = match ctrl {
                0x000..=0x0ff => format!(
                    "quad_perm:[{},{},{},{}]",
                    ctrl & 3,
                    ctrl >> 2 & 3,
                    ctrl >> 4 & 3,
                    ctrl >> 6 & 3
                ),
                0x101..=0x10f => format!("row_shl:{}", ctrl & 0xf),
                0x111..=0x11f => format!("row_shr:{}", ctrl & 0xf),
                0x121..=0x12f => format!("row_ror:{}", ctrl & 0xf),
                0x140 => "row_mirror".to_owned(),
                0x141 => "row_half_mirror".to_owned(),
                0x150..=0x15f => format!("row_share:{}", ctrl & 0xf),
                0x160..=0x16f => format!("row_xmask:{}", ctrl & 0xf),
                _ => format!("dpp_ctrl:0x{ctrl:x}"),
            };
            suffix(&mut out, &text);
            if row_mask != 0xf {
                suffix(&mut out, &format!("row_mask:0x{row_mask:x}"));
            }
            if bank_mask != 0xf {
                suffix(&mut out, &format!("bank_mask:0x{bank_mask:x}"));
            }
            if bound_ctrl {
                suffix(&mut out, "bound_ctrl:1");
            }
            if fi {
                suffix(&mut out, "fi:1");
            }
        }
        Some(Dpp::Lanes { sel, fi }) => {
            let lanes: Vec<String> = (0..8)
                .map(|index| ((sel >> (3 * index)) & 7).to_string())
                .collect();
            suffix(&mut out, &format!("dpp8:[{}]", lanes.join(",")));
            if fi {
                suffix(&mut out, "fi:1");
            }
        }
        None => {}
    }
    out
}

fn read_valu(instr: &Instr) -> Valu {
    let name = instr.opcode.mnemonic();
    // No operands; the console compiler stores a shader hash in their fields.
    if matches!(name, "v_nop" | "v_pipeflush" | "v_clrexcp") {
        return Valu::default();
    }
    match instr.encoding {
        Encoding::Vop1 | Encoding::Vop1InstLiteral => vop1_valu(instr),
        Encoding::Vop2 | Encoding::Vop2InstLiteral => vop2_valu(instr),
        Encoding::Vopc | Encoding::VopcInstLiteral => vopc_valu(instr),
        Encoding::Vop1VopSdwa => sdwa_valu(instr, 1, false),
        Encoding::Vop2VopSdwa | Encoding::Vop2VopSdwaSdstEnc => sdwa_valu(instr, 2, false),
        Encoding::VopcVopSdwaSdstEnc => sdwa_valu(instr, 2, true),
        Encoding::Vop1VopDpp8 => dpp8_valu(instr, 1),
        Encoding::Vop2VopDpp8 => dpp8_valu(instr, 2),
        Encoding::Vop1VopDpp16 => dpp16_valu(instr, 1),
        Encoding::Vop2VopDpp16 => dpp16_valu(instr, 2),
        _ => vop3_valu(instr),
    }
}

fn vop1_valu(instr: &Instr) -> Valu {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (dst_dwords, src_dwords) = valu_dwords(name);
    Valu {
        dst: Some(valu_dst_text(fields, name, dst_dwords)),
        src: vec![source_text(fields, "SRC0", src_dwords[0])],
        ..Valu::default()
    }
}

fn vop2_valu(instr: &Instr) -> Valu {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (dst_dwords, src_dwords) = valu_dwords(name);
    let src0 = source_text(fields, "SRC0", src_dwords[0]);
    let src1 = vector_text(fields, "VSRC1", src_dwords[1]);
    let mut src = match name {
        n if n.ends_with("mk_f32") || n.ends_with("mk_f16") => {
            vec![src0, literal_text(fields), src1]
        }
        n if n.ends_with("ak_f32") || n.ends_with("ak_f16") => {
            vec![src0, src1, literal_text(fields)]
        }
        _ => vec![src0, src1],
    };
    if carries_in(name) {
        src.push(register_text(Operand::Vcc, LANES));
    }
    Valu {
        dst: Some(valu_dst_text(fields, name, dst_dwords)),
        carry: name
            .ends_with("_co_ci_u32")
            .then(|| register_text(Operand::Vcc, LANES)),
        src,
        ..Valu::default()
    }
}

fn vopc_valu(instr: &Instr) -> Valu {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (_dst_dwords, src_dwords) = valu_dwords(name);
    Valu {
        dst: Some(mask_text(name)),
        src: vec![
            source_text(fields, "SRC0", src_dwords[0]),
            vector_text(fields, "VSRC1", src_dwords[1]),
        ],
        ..Valu::default()
    }
}

fn sdwa_valu(instr: &Instr, sources: usize, compare: bool) -> Valu {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (dst_dwords, src_dwords) = valu_dwords(name);
    let code = |field: &str| fields.get(field).unwrap_or(0);
    let mut src = Vec::new();
    let mut src0 = code("VSRC0");
    // `S0`/`S1` select an SGPR or constant instead of a VGPR.
    if code("S0") == 0 {
        src0 += 256;
    }
    src.push(code_source_text(src0, src_dwords[0], 0));
    if sources > 1 {
        let mut src1 = code("VSRC1");
        if code("S1") == 0 {
            src1 += 256;
        }
        src.push(code_source_text(src1, src_dwords[1], 0));
    }
    let neg = code("SRC0_NEG") as u8 | (code("SRC1_NEG") as u8) << 1;
    let abs = code("SRC0_ABS") as u8 | (code("SRC1_ABS") as u8) << 1;
    // The `SDST` forms spend the `DST_SEL`/`DST_UNUSED` bits on `SD`/`SDST`, so an absent field
    // means "no selection" (6) and "pad" (0), not `BYTE_0`.
    let src_sel = [
        fields.get("SRC0_SEL").unwrap_or(6) as u8,
        fields.get("SRC1_SEL").unwrap_or(6) as u8,
    ];
    let sext = code("SRC0_SEXT") as u8 | (code("SRC1_SEXT") as u8) << 1;
    let mut v = Valu {
        src,
        neg,
        abs,
        ..Valu::default()
    };
    if compare {
        let sdst = if code("SD") == 1 {
            scalar_text(fields, "SDST", LANES)
        } else {
            mask_text(name)
        };
        v.dst = Some(sdst);
        v.sdwa = Some(Sdwa {
            dst_sel: 6,
            dst_unused: 0,
            src_sel,
            sext,
        });
    } else {
        v.dst = Some(valu_dst_text(fields, name, dst_dwords));
        v.clamp = bit(fields, "CLAMP");
        v.omod = code("OMOD") as u8;
        if sources > 1 && carries_in(name) {
            // The carry arrives in the implicit VCC, after the encoded sources.
            v.src.push(register_text(Operand::Vcc, LANES));
        }
        // `SDST` carries the second destination (`v_add_co_ci_u32`'s carry-out) when `SD` is
        // set; VIctory reads the name and prints VCC. The field is authoritative.
        v.carry = if fields.get("SDST").is_some() && bit(fields, "SD") {
            Some(scalar_text(fields, "SDST", 1))
        } else {
            name.ends_with("_co_ci_u32")
                .then(|| register_text(Operand::Vcc, LANES))
        };
        v.sdwa = Some(Sdwa {
            dst_sel: fields.get("DST_SEL").unwrap_or(6) as u8,
            dst_unused: fields.get("DST_UNUSED").unwrap_or(0) as u8,
            src_sel,
            sext,
        });
    }
    v
}

fn dpp8_valu(instr: &Instr, sources: usize) -> Valu {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (dst_dwords, src_dwords) = valu_dwords(name);
    let mut src = vec![vector_text(fields, "VSRC0", src_dwords[0])];
    if sources > 1 {
        src.push(vector_text(fields, "VSRC1", src_dwords[1]));
    }
    let sel: u32 = (0..8).fold(0, |sel, index| {
        let field = [
            "LANE_SEL_0",
            "LANE_SEL_1",
            "LANE_SEL_2",
            "LANE_SEL_3",
            "LANE_SEL_4",
            "LANE_SEL_5",
            "LANE_SEL_6",
            "LANE_SEL_7",
        ][index];
        sel | fields.get(field).unwrap_or(0) << (3 * index)
    });
    Valu {
        dst: Some(valu_dst_text(fields, name, dst_dwords)),
        src,
        dpp: Some(Dpp::Lanes {
            sel,
            fi: fields.get("SRC0") == Some(0xea),
        }),
        ..Valu::default()
    }
}

fn dpp16_valu(instr: &Instr, sources: usize) -> Valu {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (dst_dwords, src_dwords) = valu_dwords(name);
    let mut src = vec![vector_text(fields, "VSRC0", src_dwords[0])];
    if sources > 1 {
        src.push(vector_text(fields, "VSRC1", src_dwords[1]));
    }
    Valu {
        dst: Some(valu_dst_text(fields, name, dst_dwords)),
        src,
        neg: fields.get("SRC0_NEG").unwrap_or(0) as u8
            | (fields.get("SRC1_NEG").unwrap_or(0) as u8) << 1,
        abs: fields.get("SRC0_ABS").unwrap_or(0) as u8
            | (fields.get("SRC1_ABS").unwrap_or(0) as u8) << 1,
        dpp: Some(Dpp::Row {
            ctrl: fields.get("DPP_CTRL").unwrap_or(0) as u16,
            row_mask: fields.get("ROW_MASK").unwrap_or(0) as u8,
            bank_mask: fields.get("BANK_MASK").unwrap_or(0) as u8,
            bound_ctrl: bit(fields, "BOUND_CTRL"),
            fi: bit(fields, "FI"),
        }),
        ..Valu::default()
    }
}

fn vop3_valu(instr: &Instr) -> Valu {
    let fields = &instr.fields;
    let name = instr.opcode.mnemonic();
    let (dst_dwords, src_dwords) = valu_dwords(name);
    let vop3p = matches!(instr.encoding, Encoding::Vop3p | Encoding::Vop3pInstLiteral);
    let bits = opcode_bits(instr);
    // VOP3 opcodes below 0x100 are the compares: `v_cmpx` writes the lane mask to EXEC, plain
    // `v_cmp` its encoded scalar destination.
    let compare = !vop3p && bits < 0x100;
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
    let literal = fields.literal().unwrap_or(0);
    let mut src = Vec::new();
    let mut src0_high = false;
    for index in 0..count {
        let field = VOP3_SOURCES[index];
        if index == 0 && name.starts_with("v_interp_") {
            let code = fields.get(field).unwrap_or(0);
            src.push(attr_text((code & 0x3f) as u8, (code >> 6 & 3) as u8));
            src0_high = code >> 8 & 1 == 1;
        } else if index == 2 && carry_in {
            src.push(code_source_text(
                fields.get(field).unwrap_or(0),
                LANES,
                literal,
            ));
        } else {
            src.push(code_source_text(
                fields.get(field).unwrap_or(0),
                src_dwords[index],
                literal,
            ));
        }
    }
    let mut v = Valu {
        dst: Some(if compare {
            if name.starts_with("v_cmpx") {
                mask_text(name)
            } else {
                scalar_text(fields, "VDST", LANES)
            }
        } else {
            valu_dst_text(fields, name, dst_dwords)
        }),
        src,
        src0_high,
        clamp: bit(fields, "CLAMP"),
        neg: fields.get("NEG").unwrap_or(0) as u8,
        ..Valu::default()
    };
    if vop3p {
        v.neg_hi = fields.get("NEG_HI").unwrap_or(0) as u8;
        v.opsel = fields.get("OP_SEL").unwrap_or(0) as u8;
        v.opsel_hi = (fields.get("OP_SEL_HI").unwrap_or(0)
            | fields.get("OP_SEL_HI_2").unwrap_or(0) << 2) as u8;
    } else {
        v.omod = fields.get("OMOD").unwrap_or(0) as u8;
        v.abs = fields.get("ABS").unwrap_or(0) as u8;
        v.opsel = fields.get("OP_SEL").unwrap_or(0) as u8;
        v.carry =
            (fields.get("SDST").is_some() && !compare).then(|| scalar_text(fields, "SDST", LANES));
    }
    v
}

const VOP3_SOURCES: [&str; 3] = ["SRC0", "SRC1", "SRC2"];

fn mask_text(name: &str) -> String {
    let mask = if name.starts_with("v_cmpx") {
        Operand::Exec
    } else {
        Operand::Vcc
    };
    register_text(mask, LANES)
}

pub(crate) fn carries_in(name: &str) -> bool {
    name.ends_with("_co_ci_u32") || name == "v_cndmask_b32"
}

fn valu_dst_text(fields: &Fields, name: &str, dwords: u8) -> String {
    match name {
        "v_readlane_b32" | "v_readfirstlane_b32" => scalar_text(fields, "VDST", 1),
        _ => vector_text(fields, "VDST", dwords),
    }
}

/// The `OP` value of this instruction in its own encoding's table.
pub(crate) fn opcode_bits(instr: &Instr) -> u32 {
    instr
        .encoding
        .opcodes()
        .iter()
        .find(|entry| entry.opcode == instr.opcode)
        .map_or(0, |entry| entry.opcode_bits)
}

/// VOP3 opcodes that take two sources; the rest take three.
pub(crate) const VOP3_TWO_SOURCES: &[&str] = &[
    "v_add_f64",
    "v_mul_f64",
    "v_min_f64",
    "v_max_f64",
    "v_ldexp_f64",
    "v_mul_lo_u32",
    "v_mul_hi_u32",
    "v_mul_lo_i32",
    "v_mul_hi_i32",
    "v_trig_preop_f64",
    "v_lshlrev_b64",
    "v_lshrrev_b64",
    "v_ashrrev_i64",
    "v_add_nc_u16",
    "v_sub_nc_u16",
    "v_mul_lo_u16",
    "v_lshrrev_b16",
    "v_ashrrev_i16",
    "v_max_u16",
    "v_max_i16",
    "v_min_u16",
    "v_min_i16",
    "v_add_nc_i16",
    "v_sub_nc_i16",
    "v_add_co_u32",
    "v_sub_co_u32",
    "v_subrev_co_u32",
    "v_pack_b32_f16",
    "v_cvt_pknorm_i16_f16",
    "v_cvt_pknorm_u16_f16",
    "v_lshlrev_b16",
    "v_interp_p1ll_f16",
    "v_readlane_b32",
    "v_writelane_b32",
    "v_ldexp_f32",
    "v_bfm_b32",
    "v_bcnt_u32_b32",
    "v_mbcnt_lo_u32_b32",
    "v_mbcnt_hi_u32_b32",
    "v_cvt_pknorm_i16_f32",
    "v_cvt_pknorm_u16_f32",
    "v_cvt_pk_u16_u32",
    "v_cvt_pk_i16_i32",
    "v_sub_nc_i32",
    "v_add_nc_i32",
];

// ---------------------------------------------------------------------------------------------
// Cache flags and operand widths
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Cache {
    glc: bool,
    slc: bool,
    dlc: bool,
}

fn cache_of(fields: &Fields) -> Cache {
    Cache {
        glc: bit(fields, "GLC"),
        slc: bit(fields, "SLC"),
        dlc: bit(fields, "DLC"),
    }
}

/// Image operations write `dlc` before `glc` and `slc`; the rest write it last.
fn cache_flags(out: &mut String, cache: Cache, dlc_first: bool) {
    let order = if dlc_first {
        [(cache.dlc, "dlc"), (cache.glc, "glc"), (cache.slc, "slc")]
    } else {
        [(cache.glc, "glc"), (cache.slc, "slc"), (cache.dlc, "dlc")]
    };
    for (on, text) in order {
        if on {
            suffix(out, text);
        }
    }
}

fn buffer_format(format: u8) -> String {
    const NAMES: [&str; 78] = [
        "INVALID",
        "8_UNORM",
        "8_SNORM",
        "8_USCALED",
        "8_SSCALED",
        "8_UINT",
        "8_SINT",
        "16_UNORM",
        "16_SNORM",
        "16_USCALED",
        "16_SSCALED",
        "16_UINT",
        "16_SINT",
        "16_FLOAT",
        "8_8_UNORM",
        "8_8_SNORM",
        "8_8_USCALED",
        "8_8_SSCALED",
        "8_8_UINT",
        "8_8_SINT",
        "32_UINT",
        "32_SINT",
        "32_FLOAT",
        "16_16_UNORM",
        "16_16_SNORM",
        "16_16_USCALED",
        "16_16_SSCALED",
        "16_16_UINT",
        "16_16_SINT",
        "16_16_FLOAT",
        "10_11_11_UNORM",
        "10_11_11_SNORM",
        "10_11_11_USCALED",
        "10_11_11_SSCALED",
        "10_11_11_UINT",
        "10_11_11_SINT",
        "10_11_11_FLOAT",
        "11_11_10_UNORM",
        "11_11_10_SNORM",
        "11_11_10_USCALED",
        "11_11_10_SSCALED",
        "11_11_10_UINT",
        "11_11_10_SINT",
        "11_11_10_FLOAT",
        "10_10_10_2_UNORM",
        "10_10_10_2_SNORM",
        "10_10_10_2_USCALED",
        "10_10_10_2_SSCALED",
        "10_10_10_2_UINT",
        "10_10_10_2_SINT",
        "2_10_10_10_UNORM",
        "2_10_10_10_SNORM",
        "2_10_10_10_USCALED",
        "2_10_10_10_SSCALED",
        "2_10_10_10_UINT",
        "2_10_10_10_SINT",
        "8_8_8_8_UNORM",
        "8_8_8_8_SNORM",
        "8_8_8_8_USCALED",
        "8_8_8_8_SSCALED",
        "8_8_8_8_UINT",
        "8_8_8_8_SINT",
        "32_32_UINT",
        "32_32_SINT",
        "32_32_FLOAT",
        "16_16_16_16_UNORM",
        "16_16_16_16_SNORM",
        "16_16_16_16_USCALED",
        "16_16_16_16_SSCALED",
        "16_16_16_16_UINT",
        "16_16_16_16_SINT",
        "16_16_16_16_FLOAT",
        "32_32_32_UINT",
        "32_32_32_SINT",
        "32_32_32_FLOAT",
        "32_32_32_32_UINT",
        "32_32_32_32_SINT",
        "32_32_32_32_FLOAT",
    ];
    NAMES
        .get(usize::from(format))
        .map_or_else(|| format.to_string(), |name| format!("BUF_FMT_{name}"))
}

/// Dwords of a type suffix such as `b64` or `f32`.
fn type_dwords(token: &str) -> u8 {
    match token {
        "b64" | "u64" | "i64" | "f64" => 2,
        _ => 1,
    }
}

/// (sdst, ssrc0, ssrc1) dwords of a scalar ALU opcode.
pub(crate) fn salu_dwords(name: &str) -> (u8, [u8; 2]) {
    match name {
        "s_lshl_b64" | "s_lshr_b64" | "s_ashr_i64" | "s_bfe_u64" | "s_bfe_i64"
        | "s_bitcmp0_b64" | "s_bitcmp1_b64" => (2, [2, 1]),
        "s_bfm_b64" | "s_bitset0_b64" | "s_bitset1_b64" | "s_bitreplicate_b64_b32" => (2, [1, 1]),
        "s_bcnt0_i32_b64" | "s_bcnt1_i32_b64" | "s_ff0_i32_b64" | "s_ff1_i32_b64"
        | "s_flbit_i32_b64" | "s_flbit_i32_i64" => (1, [2, 2]),
        _ => {
            let n = type_dwords(name.rsplit('_').next().unwrap_or_default());
            (n, [n, n])
        }
    }
}

/// (vdst, [src0, src1, src2]) dwords of a VALU opcode.
pub(crate) fn valu_dwords(name: &str) -> (u8, [u8; 3]) {
    let parts: Vec<&str> = name.split('_').collect();
    match name {
        "v_lshlrev_b64" | "v_lshrrev_b64" | "v_ashrrev_i64" => (2, [1, 2, 2]),
        "v_ldexp_f64" | "v_trig_preop_f64" | "v_cmp_class_f64" | "v_cmpx_class_f64" => {
            (2, [2, 1, 2])
        }
        "v_mad_u64_u32" | "v_mad_i64_i32" => (2, [1, 1, 2]),
        "v_qsad_pk_u16_u8" | "v_mqsad_pk_u16_u8" => (2, [2, 1, 2]),
        "v_mqsad_u32_u8" => (4, [2, 1, 4]),
        "v_frexp_exp_i32_f64" => (1, [2; 3]),
        _ if parts.len() == 4 && parts[1] == "cvt" => {
            (type_dwords(parts[2]), [type_dwords(parts[3]); 3])
        }
        _ => {
            let n = type_dwords(parts.last().copied().unwrap_or_default());
            (n, [n; 3])
        }
    }
}

/// Dwords of loaded, stored or atomic data, from the opcode name.
pub(crate) fn data_dwords(name: &str) -> u8 {
    let mut n: u8 = 1;
    for token in name.split('_') {
        n = match token {
            "dwordx2" | "x2" | "xy" | "b64" | "u64" | "i64" | "f64" => 2,
            "dwordx3" | "xyz" | "b96" => 3,
            "dwordx4" | "xyzw" | "b128" => 4,
            "dwordx8" => 8,
            "dwordx16" => 16,
            _ => n,
        };
    }
    if name.contains("cmpswap") {
        n *= 2;
    }
    if name.contains("format_d16") {
        n = n.div_ceil(2);
    }
    n
}

/// LDS opcodes on two addresses (`ds_read2_b32`…), which write `offset0` and `offset1`.
pub(crate) fn ds_pair(name: &str) -> bool {
    name.split('_').any(|token| {
        ["read2", "write2", "wrxchg2"]
            .iter()
            .any(|prefix| token.starts_with(prefix))
    })
}

/// Address dwords of an image opcode: offset, bias, compare, derivatives, coordinates, then
/// LOD/clamp/mip, packed in pairs with `a16`.
pub(crate) fn image_addr_dwords(name: &str, dim: u8, a16: bool) -> u8 {
    // (coordinates, derivatives per direction) for 1D 2D 3D CUBE 1D_ARRAY 2D_ARRAY 2D_MSAA
    // 2D_MSAA_ARRAY.
    const DIMS: [(u8, u8); 8] = [
        (1, 1),
        (2, 2),
        (3, 3),
        (3, 2),
        (2, 1),
        (3, 2),
        (3, 2),
        (4, 2),
    ];
    let (coords, grads) = DIMS[usize::from(dim & 7)];
    match name {
        "image_bvh_intersect_ray" => return if a16 { 8 } else { 11 },
        "image_bvh64_intersect_ray" => return if a16 { 9 } else { 12 },
        "image_get_resinfo" => return 1,
        _ => {}
    }
    let (mut whole, mut derivs, mut packed): (u8, u8, u8) = (0, 0, coords);
    if let Some(rest) = name
        .strip_prefix("image_sample")
        .or_else(|| name.strip_prefix("image_gather4"))
    {
        for token in rest.split('_') {
            match token {
                "o" | "b" | "c" => whole += 1,
                "d" | "cd" => derivs = grads,
                "l" | "cl" => packed += 1,
                _ => {}
            }
        }
    } else if name.contains("_mip") {
        packed += 1;
    }
    if a16 {
        whole + 2 * derivs.div_ceil(2) + packed.div_ceil(2)
    } else {
        whole + 2 * derivs + packed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated::Opcode;
    use crate::isa::{decode_one, decode_program, encode};

    /// The text of each instruction in `words`, each decoded at its own pc.
    fn texts(words: &[u32]) -> Vec<String> {
        let mut out = Vec::new();
        let mut pc = 0;
        while pc < words.len() {
            let instr = decode_one(words, pc).unwrap_or_else(|error| panic!("dword {pc}: {error}"));
            pc += usize::from(instr.len);
            out.push(disassemble(&instr));
        }
        out
    }

    fn one(words: &[u32]) -> String {
        let text = texts(words);
        assert_eq!(text.len(), 1, "{text:?}");
        text[0].clone()
    }

    fn empty_fields(encoding: Encoding) -> Fields {
        Fields::new(encoding)
    }

    fn built(opcode: Opcode, encoding: Encoding, set: &[(&str, u32)]) -> Instr {
        let mut instr = Instr::new(opcode, encoding);
        for (name, value) in set {
            assert!(
                instr.fields.set(name, *value),
                "{encoding:?} has no field {name}"
            );
        }
        instr
    }

    #[test]
    fn scalar() {
        // Built with the encoder: four adjacent 32-bit literal encodings in one array would be
        // 32 hex digits, which `cargo xtask policy` reads as possible key material.
        let mut program = encode(&built(
            Opcode::SCbranchExecz,
            Encoding::Sopp,
            &[("SIMM16", 1)],
        ));
        program.extend(encode(&built(
            Opcode::SWaitcnt,
            Encoding::Sopp,
            &[("SIMM16", 0x70)],
        )));
        let mut mov = Instr::new(Opcode::SMovB32, Encoding::Sop1InstLiteral);
        assert!(mov.fields.set("SDST", 0));
        assert!(mov.fields.set_literal(0x1234_5678));
        program.extend(encode(&mov));
        assert_eq!(
            texts(&program),
            [
                "s_cbranch_execz label_0008",
                "s_waitcnt vmcnt(0) & lgkmcnt(0)",
                "s_mov_b32 s0, lit(0x12345678)",
            ]
        );
        assert_eq!(one(&[0x8782_027E]), "s_and_b64 s[2:3], exec, s[2:3]");
        assert_eq!(
            one(&[0xF408_0501, 0xFA00_0040]),
            "s_load_dwordx4 s[20:23], s[2:3], 0x000040"
        );
        assert_eq!(
            one(&[0xF420_0144, 0x0400_0000]),
            "s_buffer_load_dword s5, s[8:11], s2"
        );
        // The read-only source codes 251-253 keep VIctory's `src_*` spelling.
        assert_eq!(
            disassemble(&built(
                Opcode::SMovB32,
                Encoding::Sop1,
                &[("SDST", 0), ("SSRC0", 253)],
            )),
            "s_mov_b32 s0, src_scc"
        );
    }

    #[test]
    fn lane_masks_use_the_wave64_spelling() {
        // The disassembler has no wave size: the compiler targets wave64 (ADR 0004), so a lane
        // mask is the whole pair. VIctory's wave32 spellings (`vcc_lo`, `s6`) are not produced.
        assert_eq!(one(&[0x7C08_06F0]), "v_cmp_gt_f32 vcc, 0.5, v3");
        assert_eq!(
            one(&[0xD401_0106, 0x0001_E501]),
            "v_cmp_lt_f32 s[6:7], abs(v1), 1.0"
        );
        assert_eq!(one(&[0x0202_0480]), "v_cndmask_b32 v1, 0, v2, vcc");
        assert_eq!(one(&[0x5006_0801]), "v_add_co_ci_u32 v3, vcc, s1, v4, vcc");
    }

    #[test]
    fn vop3_cmpx_writes_exec_and_cmp_names_its_scalar_destination() {
        // `v_cmpx_eq_u32 vcc, s0, v2` in VOP3: the encoded VDST is ignored; the mask written is
        // EXEC, in the same `exec` spelling the VOPC form uses.
        assert_eq!(
            disassemble(&built(
                Opcode::VCmpxEqU32,
                Encoding::Vop3,
                &[("VDST", 106), ("SRC0", 0), ("SRC1", 258)],
            )),
            "v_cmpx_eq_u32 exec, s0, v2"
        );
        // Plain `v_cmp_eq_u32 s6, s0, v2`: the encoded scalar destination is printed.
        assert_eq!(
            disassemble(&built(
                Opcode::VCmpEqU32,
                Encoding::Vop3,
                &[("VDST", 6), ("SRC0", 0), ("SRC1", 258)],
            )),
            "v_cmp_eq_u32 s[6:7], s0, v2"
        );
    }

    #[test]
    fn vector_modifiers() {
        assert_eq!(
            one(&[0x1004_0AFF, 0x3F00_0001]),
            "v_mul_f32 v2, lit(0x3f000001), v5"
        );
        assert_eq!(
            one(&[0xD54B_8004, 0x2BC0_0501]),
            "v_fma_f32 v4, -v1, s2, 0.5 mul:2 clamp"
        );
        assert_eq!(
            one(&[0x7E02_16F9, 0x0605_0602]),
            "v_cvt_f32_f16 v1, v2 src0_sel:WORD_1"
        );
        assert_eq!(
            one(&[0x7E06_02E9, 0x0539_7701]),
            "v_mov_b32 v3, v1 dpp8:[7,6,5,4,3,2,1,0]"
        );
        assert_eq!(
            one(&[0x7E0A_02FA, 0xFF08_B106]),
            "v_mov_b32 v5, v6 quad_perm:[1,0,3,2] bound_ctrl:1"
        );
        assert_eq!(
            one(&[0xCC20_0C01, 0x2C10_0702]),
            "v_fma_mix_f32 v1, -sel_hi(v2), s3, abs(v4)"
        );
        // VOP3 interpolation: the attribute's half-selection bit is the trailing `high`, once.
        assert_eq!(
            disassemble(&built(
                Opcode::VInterpP2F16,
                Encoding::Vop3,
                &[("VDST", 1), ("SRC0", 0x141), ("SRC1", 258), ("SRC2", 259)],
            )),
            "v_interp_p2_f16 v1, v2, attr1.y, v3 high"
        );
    }

    #[test]
    fn sdwa_sources_and_destinations_are_named() {
        // VOP1 SDWA with `S0` set: the source is the scalar code, sign-extended.
        assert_eq!(
            disassemble(&built(
                Opcode::VMovB32,
                Encoding::Vop1VopSdwa,
                &[
                    ("SRC0", 0xf9),
                    ("VDST", 3),
                    ("VSRC0", 1),
                    ("S0", 1),
                    ("SRC0_SEXT", 1),
                    ("DST_SEL", 6),
                    ("SRC0_SEL", 4),
                    ("SRC1_SEL", 6),
                ],
            )),
            "v_mov_b32 v3, sext(s1) src0_sel:WORD_0"
        );
        // VOP2 SDWA with `SD`/`SDST`: the carry-out is the SDST register, and the carry-in VCC
        // follows the encoded sources.
        assert_eq!(
            disassemble(&built(
                Opcode::VAddCoCiU32,
                Encoding::Vop2VopSdwaSdstEnc,
                &[
                    ("SRC0", 0xf9),
                    ("VDST", 3),
                    ("VSRC0", 1),
                    ("VSRC1", 2),
                    ("SD", 1),
                    ("SDST", 5),
                    ("SRC0_SEL", 6),
                    ("SRC1_SEL", 6),
                ],
            )),
            "v_add_co_ci_u32 v3, s5, v1, v2, vcc"
        );
        // VOPC SDWA writes the compare result to `SDST` when `SD` is set, otherwise to the mask.
        let compare = |sdst: u32, sd: u32| {
            disassemble(&built(
                Opcode::VCmpGtF32,
                Encoding::VopcVopSdwaSdstEnc,
                &[
                    ("SRC0", 0xf9),
                    ("VSRC0", 1),
                    ("VSRC1", 2),
                    ("SD", sd),
                    ("SDST", sdst),
                    ("SRC0_SEL", 6),
                    ("SRC1_SEL", 6),
                ],
            ))
        };
        assert_eq!(compare(5, 1), "v_cmp_gt_f32 s[5:6], v1, v2");
        assert_eq!(compare(0, 0), "v_cmp_gt_f32 vcc, v1, v2");
    }

    #[test]
    fn vop3_sdst_is_the_carry_destination() {
        assert_eq!(
            disassemble(&built(
                Opcode::VAddCoU32,
                Encoding::Vop3SdstEnc,
                &[("VDST", 2), ("SDST", 3), ("SRC0", 257), ("SRC1", 260)],
            )),
            "v_add_co_u32 v2, s[3:4], v1, v4"
        );
    }

    #[test]
    fn interpolation_operands_are_named() {
        assert_eq!(
            disassemble(&built(
                Opcode::VInterpP1F32,
                Encoding::Vintrp,
                &[("VDST", 4), ("VSRC", 2), ("ATTR", 1), ("ATTRCHAN", 1)],
            )),
            "v_interp_p1_f32 v4, v2, attr1.y"
        );
        assert_eq!(
            disassemble(&built(
                Opcode::VInterpMovF32,
                Encoding::Vintrp,
                &[("VDST", 1), ("VSRC", 0), ("ATTR", 0), ("ATTRCHAN", 0)],
            )),
            "v_interp_mov_f32 v1, p10, attr0.x"
        );
    }

    #[test]
    fn scratch_takes_no_vgpr_address_with_an_sgpr_base() {
        assert_eq!(
            disassemble(&built(
                Opcode::ScratchLoadDword,
                Encoding::FlatScratch,
                &[("VDST", 1), ("ADDR", 2), ("SADDR", 0)],
            )),
            "scratch_load_dword v1, off, s0"
        );
        assert_eq!(
            disassemble(&built(
                Opcode::ScratchLoadDword,
                Encoding::FlatScratch,
                &[("VDST", 1), ("ADDR", 2), ("SADDR", 125)],
            )),
            "scratch_load_dword v1, v2, null"
        );
    }

    #[test]
    fn mtbuf_names_its_format() {
        assert_eq!(
            disassemble(&built(
                Opcode::TbufferLoadFormatXy,
                Encoding::Mtbuf,
                &[
                    ("VDATA", 1),
                    ("VADDR", 2),
                    ("SRSRC", 1),
                    ("SOFFSET", 0),
                    ("OFFSET", 8),
                    ("FORMAT", 22),
                ],
            )),
            "tbuffer_load_format_xy v[1:2], v2, s[4:7], s0 offset:8 format:[BUF_FMT_32_FLOAT]"
        );
    }

    #[test]
    fn memory_and_export() {
        assert_eq!(
            one(&[0xE034_7010, 0x0102_0402]),
            "buffer_load_dwordx2 v[4:5], v[2:3], s[8:11], s1 idxen offen offset:16 glc"
        );
        assert_eq!(
            one(&[0xD8DC_0302, 0x0600_0001]),
            "ds_read2_b32 v[6:7], v1 offset0:2 offset1:3"
        );
        assert_eq!(
            one(&[0xF800_1C0F, 0x0000_0302]),
            "exp mrt0, v2, v2, v3, v3 done compr vm"
        );
    }

    #[test]
    fn image_d16_data_is_packed() {
        // Three f16 channels occupy two VGPRs; NSA lists the addresses.
        assert_eq!(
            one(&[0xF09C_070A, 0x8024_0801, 0x0000_0005]),
            "image_sample_lz v[8:9], [v1,v5], s[16:23], s[4:7] dmask:0x7 \
             dim:SQ_RSRC_IMG_2D d16"
        );
        let instr = decode_one(&[0xF09C_070A, 0x8024_0801, 0x0000_0005], 0)
            .expect("the image instruction decodes");
        assert_eq!(instr.encoding, Encoding::MimgNsa1);
        assert_eq!(instr.fields.vector("VDATA"), Some(Operand::Vgpr(8)));
        assert_eq!(instr.fields.vector("VADDR"), Some(Operand::Vgpr(1)));
        assert_eq!(instr.fields.vector("VADDRA"), Some(Operand::Vgpr(5)));
    }

    #[test]
    fn an_operand_without_a_name_is_marked_not_dropped() {
        let mut fields = empty_fields(Encoding::Sop1);
        assert!(fields.set("SDST", 0));
        assert!(fields.set("SSRC0", 235));
        let instr = Instr {
            opcode: Opcode::SMovB32,
            encoding: Encoding::Sop1,
            fields,
            len: 1,
        };
        assert_eq!(disassemble(&instr), "s_mov_b32 s0, src_shared_base");

        let mut fields = empty_fields(Encoding::Sop1);
        assert!(fields.set("SDST", 0));
        assert!(fields.set("SSRC0", 230));
        let instr = Instr {
            opcode: Opcode::SMovB32,
            encoding: Encoding::Sop1,
            fields,
            len: 1,
        };
        assert_eq!(disassemble(&instr), "s_mov_b32 s0, <src 230>");
    }

    #[test]
    fn a_backward_branch_target_is_printed_as_its_two_complement_offset() {
        // VIctory formats the target with `{:04X}` over a signed byte offset; a backward target
        // is therefore its 64-bit two's-complement hex. Kept as ported.
        let mut branch = Instr::canonical(Opcode::SBranch);
        assert!(branch.fields.set("SIMM16", 0xfffe)); // -2 dwords
        assert_eq!(disassemble(&branch), "s_branch label_FFFFFFFFFFFFFFFC");
    }

    #[test]
    fn a_program_is_one_line_per_instruction_with_its_dword_pc() {
        let mut code = encode(&built(
            Opcode::SMovB32,
            Encoding::Sop1,
            &[("SDST", 0), ("SSRC0", 0)],
        ));
        code.extend(encode(&Instr::canonical(Opcode::SEndpgm)));
        let program = decode_program(&code).expect("the program decodes");

        assert_eq!(
            disassemble_program(&program),
            "0: s_mov_b32 s0, s0\n1: s_endpgm"
        );
    }

    /// A program built with the encoder, covering each operand shape once.
    fn snapshot_program() -> Vec<Instr> {
        let mut literal = built(
            Opcode::VMulF32,
            Encoding::Vop2InstLiteral,
            &[("VDST", 6), ("VSRC1", 2)],
        );
        // `VOP2_INST_LITERAL` declares a `default` condition, so `set_literal` does not set the
        // `SRC0` marker; the literal form's marker is set by hand.
        assert!(literal.fields.set("SRC0", 0xff));
        assert!(literal.fields.set_literal(0x3f80_0000));

        vec![
            built(
                Opcode::SMovB32,
                Encoding::Sop1,
                &[("SDST", 4), ("SSRC0", 128)],
            ),
            built(
                Opcode::SAddU32,
                Encoding::Sop2,
                &[("SDST", 5), ("SSRC0", 4), ("SSRC1", 132)],
            ),
            built(Opcode::VMovB32, Encoding::Vop1, &[("VDST", 1), ("SRC0", 4)]),
            built(
                Opcode::VAddNcU32,
                Encoding::Vop2,
                &[("VDST", 2), ("SRC0", 257), ("VSRC1", 1)],
            ),
            built(
                Opcode::VFmaF32,
                Encoding::Vop3,
                &[
                    ("VDST", 0),
                    ("SRC0", 257),
                    ("SRC1", 128),
                    ("SRC2", 240),
                    ("OMOD", 1),
                    ("CLAMP", 1),
                ],
            ),
            literal,
            built(
                Opcode::GlobalLoadDword,
                Encoding::FlatGlbl,
                &[("VDST", 3), ("ADDR", 2), ("SADDR", 0), ("OFFSET", 4)],
            ),
            built(Opcode::SWaitcnt, Encoding::Sopp, &[("SIMM16", 0x70)]),
            Instr::canonical(Opcode::SEndpgm),
        ]
    }

    #[test]
    fn disassembly_of_an_encoder_built_program_matches_snapshot() {
        let mut code = Vec::new();
        for instr in snapshot_program() {
            code.extend(encode(&instr));
        }
        let program = decode_program(&code).expect("the built program decodes");

        insta::assert_snapshot!(disassemble_program(&program));
    }
}
