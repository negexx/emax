// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/lower.rs @ 4c60466140f4. Changes: the C3 scalar ALU subset only, typed errors instead of `Why`, and the shift mask and operand orders kept as VIctory states them.

//! Scalar ALU: `s_mov_b32`, the 32-bit arithmetic, logic and shifts, and `s_mul_i32`.

use crate::dxil::bitcode::Bin;
use crate::error::ShaderError;
use crate::ir::{Inst, Reg};
use crate::isa::Operand;

use super::{Kind, Lowerer, unsupported};

pub(crate) fn lower(lowerer: &mut Lowerer, inst: &Inst) -> Result<(), ShaderError> {
    let dst = destination(inst)?;
    let (value, kind) = match inst.name() {
        "s_mov_b32" => {
            let source = source(inst, "SSRC0")?;
            let typed = lowerer.typed(inst, source)?;
            (typed.v, typed.kind)
        }
        "s_add_u32" | "s_sub_u32" | "s_and_b32" | "s_or_b32" | "s_xor_b32" | "s_mul_i32" => {
            let a = lowerer.operand(inst, source(inst, "SSRC0")?, Kind::I32)?;
            let b = lowerer.operand(inst, source(inst, "SSRC1")?, Kind::I32)?;
            let op = match inst.name() {
                "s_add_u32" => Bin::Add,
                "s_sub_u32" => Bin::Sub,
                "s_and_b32" => Bin::And,
                "s_or_b32" => Bin::Or,
                "s_xor_b32" => Bin::Xor,
                _ => Bin::Mul,
            };
            (lowerer.bin(op, a, b)?, Kind::I32)
        }
        "s_lshl_b32" | "s_lshr_b32" => {
            let a = lowerer.operand(inst, source(inst, "SSRC0")?, Kind::I32)?;
            let b = lowerer.operand(inst, source(inst, "SSRC1")?, Kind::I32)?;
            let k31 = lowerer.m.i32(31);
            let shift = lowerer.bin(Bin::And, b, k31)?;
            let op = if inst.name() == "s_lshl_b32" {
                Bin::Shl
            } else {
                Bin::LShr
            };
            (lowerer.bin(op, a, shift)?, Kind::I32)
        }
        _ => return Err(unsupported(inst)),
    };
    if let Some(reg) = dst {
        lowerer.define(inst, reg, value, kind)?;
    }
    Ok(())
}

/// The destination SGPR, or `None` for `null`.
fn destination(inst: &Inst) -> Result<Option<Reg>, ShaderError> {
    match inst.instr.fields.scalar("SDST") {
        Some(Operand::Sgpr(code)) => Ok(Some(Reg::S(code))),
        Some(Operand::Null) => Ok(None),
        _ => Err(unsupported(inst)),
    }
}

/// An 8-bit scalar source field; `0xff` names the inline literal.
fn source(inst: &Inst, name: &str) -> Result<Operand, ShaderError> {
    let code = lowerer_field(inst, name)?;
    if code == 0xff {
        let literal = inst
            .instr
            .fields
            .literal()
            .ok_or_else(|| unsupported(inst))?;
        return Ok(Operand::Literal(literal));
    }
    crate::isa::scalar_operand(code).ok_or_else(|| unsupported(inst))
}

fn lowerer_field(inst: &Inst, name: &str) -> Result<u32, ShaderError> {
    inst.instr.fields.get(name).ok_or(ShaderError::Malformed {
        pc: inst.pc,
        what: "an operand field its encoding does not declare",
    })
}
