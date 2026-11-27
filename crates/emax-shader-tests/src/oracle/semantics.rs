//! The C3 subset's instruction semantics, written from AMD's RDNA2 ISA text.
//!
//! This module is the oracle half of the differential pair. It may use the generated `Opcode`
//! table and the `isa` operand accessors to read an instruction's fields, and nothing else:
//! in particular it must not import the compiler's lowering, so the two implementations can
//! disagree. `the_oracle_shares_no_code_with_the_lowering` is the missing import's test.
//!
//! Sources for the per-instruction notes below: AMD's "RDNA 2 Instructions" reference
//! (the machine-readable ISA document, RDNA2 / gfx1030 section), each instruction's
//! "Description", "Operation" and operand table:
//! - SOP1/SOP2: `S_MOV_B32`, `S_ADD_U32`, `S_SUB_U32`, `S_AND_B32`, `S_OR_B32`,
//!   `S_XOR_B32`, `S_LSHL_B32`, `S_LSHR_B32`, `S_MUL_I32`.
//! - VOP1/VOP2/VOP3: `V_MOV_B32`, the `_NC_U32` adds/subs, the bitwise forms, the reversed
//!   shifts, `V_MUL_LO_U32`, the f32 arithmetic, `V_FMA_F32` and the two conversions.
//! - GLOBAL: `GLOBAL_LOAD_DWORD` / `GLOBAL_STORE_DWORD` address formation (the VGPR pair, or a
//!   32-bit VGPR addend on an SGPR-pair base, plus the sign-extended 12-bit `offset`).
//!
//! The emitted code stores every register as its 32-bit pattern in `uint` arrays: `v[]` holds
//! the per-lane VGPRs, `s[]` the scalar registers, `win`/`off` split a 64-bit global address at
//! bit 32 (ADR 0003). A float instruction bitcasts its operands with `asfloat`/`asuint`.

use std::fmt::Write as _;

use emax_shader::isa::{Instr, Operand};

use crate::oracle::OracleError;

/// Appends the HLSL statements that execute one instruction.
pub fn instruction(instr: &Instr, pc: usize, out: &mut String) -> Result<(), OracleError> {
    let mnemonic = instr.opcode.mnemonic();
    match mnemonic {
        // S_MOV_B32: D = S0. A 32-bit move; SCC is not written for a plain move.
        "s_mov_b32" => {
            let source = value(instr, pc, source(instr, pc, "SSRC0")?)?;
            let dest = scalar_dest(instr, pc)?;
            writeln!(out, "            {dest} = {source};").map_err(write_error)
        }
        // S_ADD_U32: D = S0 + S1 (unsigned, modulo 2^32).
        "s_add_u32" => scalar_bin(instr, pc, out, "+"),
        // S_SUB_U32: D = S0 - S1 (unsigned, modulo 2^32).
        "s_sub_u32" => scalar_bin(instr, pc, out, "-"),
        // S_AND_B32: D = S0 & S1.
        "s_and_b32" => scalar_bin(instr, pc, out, "&"),
        // S_OR_B32: D = S0 | S1.
        "s_or_b32" => scalar_bin(instr, pc, out, "|"),
        // S_XOR_B32: D = S0 ^ S1.
        "s_xor_b32" => scalar_bin(instr, pc, out, "^"),
        // S_LSHL_B32: D = S0 << (S1 & 0x1F).
        "s_lshl_b32" => scalar_shift(instr, pc, out, "<<"),
        // S_LSHR_B32: D = S0 >> (S1 & 0x1F), logical.
        "s_lshr_b32" => scalar_shift(instr, pc, out, ">>"),
        // S_MUL_I32: D = low 32 bits of S0 * S1. The signedness does not reach the low word.
        "s_mul_i32" => scalar_bin(instr, pc, out, "*"),
        // V_MOV_B32: D = S0.
        "v_mov_b32" => {
            let source = value(instr, pc, source(instr, pc, "SRC0")?)?;
            let dest = vector_dest(instr, pc)?;
            writeln!(out, "            {dest} = {source};").map_err(write_error)
        }
        // V_ADD_NC_U32: D = S0 + S1 (no carry-out, modulo 2^32).
        "v_add_nc_u32" => vector_bin(instr, pc, out, "+"),
        // V_SUB_NC_U32: D = S0 - S1 (modulo 2^32).
        "v_sub_nc_u32" => vector_bin(instr, pc, out, "-"),
        // V_AND_B32: D = S0 & S1.
        "v_and_b32" => vector_bin(instr, pc, out, "&"),
        // V_OR_B32: D = S0 | S1.
        "v_or_b32" => vector_bin(instr, pc, out, "|"),
        // V_XOR_B32: D = S0 ^ S1.
        "v_xor_b32" => vector_bin(instr, pc, out, "^"),
        // V_LSHLREV_B32: D = S1 << (S0 & 0x1F). The "rev" forms read the shift from S0 and
        // the value from S1.
        "v_lshlrev_b32" => vector_shift(instr, pc, out, "<<"),
        // V_LSHRREV_B32: D = S1 >> (S0 & 0x1F), logical.
        "v_lshrrev_b32" => vector_shift(instr, pc, out, ">>"),
        // V_MUL_LO_U32: D = low 32 bits of S0 * S1.
        "v_mul_lo_u32" => {
            let a = value(instr, pc, source(instr, pc, "SRC0")?)?;
            let b = value(instr, pc, source(instr, pc, "SRC1")?)?;
            let dest = vector_dest(instr, pc)?;
            writeln!(out, "            {dest} = {a} * {b};").map_err(write_error)
        }
        // V_ADD_F32: D = S0 + S1 in IEEE 32-bit binary floating point.
        "v_add_f32" => vector_float(instr, pc, out, "emax_fadd"),
        // V_SUB_F32: D = S0 - S1.
        "v_sub_f32" => vector_float(instr, pc, out, "emax_fsub"),
        // V_MUL_F32: D = S0 * S1.
        "v_mul_f32" => vector_float(instr, pc, out, "emax_fmul"),
        // V_FMA_F32: D = S0 * S1 + S2. The oracle asks the compiler for HLSL `mad`, which is
        // DXIL's FMad, exactly the operation the lowering emits.
        "v_fma_f32" => {
            let a = value(instr, pc, source(instr, pc, "SRC0")?)?;
            let b = value(instr, pc, source(instr, pc, "SRC1")?)?;
            let c = value(instr, pc, source(instr, pc, "SRC2")?)?;
            let dest = vector_dest(instr, pc)?;
            writeln!(out, "            {dest} = emax_ffma({a}, {b}, {c});").map_err(write_error)
        }
        // V_CVT_F32_U32: D = f32(S0), an unsigned integer conversion (round to nearest even).
        "v_cvt_f32_u32" => {
            let a = value(instr, pc, source(instr, pc, "SRC0")?)?;
            let dest = vector_dest(instr, pc)?;
            writeln!(out, "            {dest} = asuint((float){a});").map_err(write_error)
        }
        // V_CVT_U32_F32: D = u32(S0), truncating toward zero. RDNA2 saturates out-of-range
        // inputs and maps NaN to 0 (VOP1 opcode 7); DXIL's fptoui leaves those results
        // unspecified, so the saturating case leans on WARP as the oracle (C6 follow-up).
        "v_cvt_u32_f32" => {
            let a = value(instr, pc, source(instr, pc, "SRC0")?)?;
            let dest = vector_dest(instr, pc)?;
            writeln!(out, "            {dest} = (uint)asfloat({a});").map_err(write_error)
        }
        // GLOBAL_LOAD_DWORD: D = mem[address], 32 bits.
        "global_load_dword" => memory(instr, pc, out, true),
        // GLOBAL_STORE_DWORD: mem[address] = S0, 32 bits.
        "global_store_dword" => memory(instr, pc, out, false),
        // S_WAITCNT: stalls until the named counters reach the requested values. It orders
        // memory operations but changes no data; the dispatcher runs instructions in order.
        "s_waitcnt" => Ok(()),
        // S_ENDPGM: ends the program. The dispatcher's block returns.
        "s_endpgm" => Ok(()),
        _ => Err(OracleError::UnsupportedInstruction { pc, mnemonic }),
    }
}

fn write_error(_: std::fmt::Error) -> OracleError {
    OracleError::Compile("writing the HLSL source failed".to_owned())
}

fn source(instr: &Instr, pc: usize, name: &'static str) -> Result<Operand, OracleError> {
    instr
        .fields
        .source(name)
        .ok_or(OracleError::UnsupportedOperand {
            pc,
            mnemonic: instr.opcode.mnemonic(),
        })
}

fn vector_operand(instr: &Instr, pc: usize, name: &'static str) -> Result<Operand, OracleError> {
    instr
        .fields
        .vector(name)
        .ok_or(OracleError::UnsupportedOperand {
            pc,
            mnemonic: instr.opcode.mnemonic(),
        })
}

fn value(instr: &Instr, pc: usize, operand: Operand) -> Result<String, OracleError> {
    Ok(match operand {
        Operand::Sgpr(code) => format!("s[{code}]"),
        Operand::Vgpr(reg) => format!("v[{reg}]"),
        Operand::Null => "0u".to_owned(),
        Operand::Inline(number) => format!("{}u", number as u32),
        Operand::InlineF32(number) => format!("{}u", number.to_bits()),
        Operand::Literal(bits) => format!("{bits}u"),
        _ => {
            return Err(OracleError::UnsupportedOperand {
                pc,
                mnemonic: instr.opcode.mnemonic(),
            });
        }
    })
}

fn scalar_dest(instr: &Instr, pc: usize) -> Result<String, OracleError> {
    match instr.fields.scalar("SDST") {
        Some(Operand::Sgpr(code)) => Ok(format!("s[{code}]")),
        // Writing `null` discards the result; the dispatcher declares a throwaway `discard`.
        Some(Operand::Null) => Ok("emax_discard".to_owned()),
        _ => Err(OracleError::UnsupportedOperand {
            pc,
            mnemonic: instr.opcode.mnemonic(),
        }),
    }
}

fn vector_dest(instr: &Instr, pc: usize) -> Result<String, OracleError> {
    match instr.fields.vector("VDST") {
        Some(Operand::Vgpr(reg)) => Ok(format!("v[{reg}]")),
        _ => Err(OracleError::UnsupportedOperand {
            pc,
            mnemonic: instr.opcode.mnemonic(),
        }),
    }
}

fn scalar_bin(
    instr: &Instr,
    pc: usize,
    out: &mut String,
    operator: &str,
) -> Result<(), OracleError> {
    let a = value(instr, pc, source(instr, pc, "SSRC0")?)?;
    let b = value(instr, pc, source(instr, pc, "SSRC1")?)?;
    let dest = scalar_dest(instr, pc)?;
    writeln!(out, "            {dest} = {a} {operator} {b};").map_err(write_error)
}

fn scalar_shift(
    instr: &Instr,
    pc: usize,
    out: &mut String,
    operator: &str,
) -> Result<(), OracleError> {
    // The ISA masks the shift count to five bits for both directions.
    let a = value(instr, pc, source(instr, pc, "SSRC0")?)?;
    let b = value(instr, pc, source(instr, pc, "SSRC1")?)?;
    let dest = scalar_dest(instr, pc)?;
    writeln!(out, "            {dest} = {a} {operator} ({b} & 31u);").map_err(write_error)
}

fn vector_bin(
    instr: &Instr,
    pc: usize,
    out: &mut String,
    operator: &str,
) -> Result<(), OracleError> {
    let a = value(instr, pc, source(instr, pc, "SRC0")?)?;
    let b = value(instr, pc, vector_operand(instr, pc, "VSRC1")?)?;
    let dest = vector_dest(instr, pc)?;
    writeln!(out, "            {dest} = {a} {operator} {b};").map_err(write_error)
}

fn vector_shift(
    instr: &Instr,
    pc: usize,
    out: &mut String,
    operator: &str,
) -> Result<(), OracleError> {
    // V_LSHLREV_B32 / V_LSHRREV_B32: D = S1 <op> (S0 & 0x1F).
    let shift = value(instr, pc, source(instr, pc, "SRC0")?)?;
    let value = value(instr, pc, vector_operand(instr, pc, "VSRC1")?)?;
    let dest = vector_dest(instr, pc)?;
    writeln!(
        out,
        "            {dest} = {value} {operator} ({shift} & 31u);"
    )
    .map_err(write_error)
}

fn vector_float(
    instr: &Instr,
    pc: usize,
    out: &mut String,
    helper: &str,
) -> Result<(), OracleError> {
    let a = value(instr, pc, source(instr, pc, "SRC0")?)?;
    let b = value(instr, pc, vector_operand(instr, pc, "VSRC1")?)?;
    let dest = vector_dest(instr, pc)?;
    writeln!(out, "            {dest} = {helper}({a}, {b});").map_err(write_error)
}

/// GLOBAL_LOAD_DWORD / GLOBAL_STORE_DWORD: form the 64-bit address, split it at bit 32, and
/// reach the window through the resource descriptor heap. An SGPR base is a 64-bit addend on its
/// own: `s[SADDR:SADDR+1] + zext(v[ADDR])`, and `v[ADDR+1]` is not read. Without a base the
/// address is the VGPR pair `v[ADDR:ADDR+1]`.
fn memory(instr: &Instr, pc: usize, out: &mut String, load: bool) -> Result<(), OracleError> {
    let mnemonic = instr.opcode.mnemonic();
    let address = match vector_operand(instr, pc, "ADDR")? {
        Operand::Vgpr(reg) => reg,
        _ => {
            return Err(OracleError::UnsupportedOperand { pc, mnemonic });
        }
    };
    let base = match instr.fields.scalar("SADDR") {
        Some(Operand::Null) => None,
        Some(Operand::Sgpr(code)) => Some(code),
        _ => {
            return Err(OracleError::UnsupportedOperand { pc, mnemonic });
        }
    };
    let offset = instr
        .fields
        .get("OFFSET")
        .ok_or(OracleError::UnsupportedOperand { pc, mnemonic })?;
    // The 12-bit global offset is sign-extended before it is added to the 64-bit address.
    let offset = sign_extend(offset, 12);

    writeln!(out, "            {{").map_err(write_error)?;
    match base {
        Some(base) => {
            // The SGPR pair is the 64-bit base; the VGPR is a zero-extended 32-bit addend and
            // the next VGPR is ignored.
            let base_hi = base.wrapping_add(1);
            writeln!(
                out,
                "                uint64_t a = (uint64_t)v[{address}] + ((uint64_t)s[{base}] | ((uint64_t)s[{base_hi}] << 32));"
            )
            .map_err(write_error)?;
        }
        None => {
            let pair = address.wrapping_add(1);
            writeln!(
                out,
                "                uint64_t a = (uint64_t)v[{address}] | ((uint64_t)v[{pair}] << 32);"
            )
            .map_err(write_error)?;
        }
    }
    if offset != 0 {
        writeln!(out, "                a = a + (uint64_t)(int)({offset});").map_err(write_error)?;
    }
    writeln!(out, "                uint win = (uint)(a >> 32);").map_err(write_error)?;
    writeln!(out, "                uint off = (uint)a;").map_err(write_error)?;
    writeln!(
        out,
        "                RWByteAddressBuffer buffer = ResourceDescriptorHeap[NonUniformResourceIndex(win)];"
    )
    .map_err(write_error)?;
    if load {
        let dest = vector_dest(instr, pc)?;
        writeln!(out, "                {dest} = buffer.Load(off);").map_err(write_error)?;
    } else {
        let data = value(instr, pc, vector_operand(instr, pc, "DATA")?)?;
        writeln!(out, "                buffer.Store(off, {data});").map_err(write_error)?;
    }
    writeln!(out, "            }}").map_err(write_error)
}

/// A 12-bit global offset, sign-extended.
fn sign_extend(value: u32, width: u32) -> i32 {
    let shift = 32 - width;
    ((value << shift) as i32) >> shift
}
