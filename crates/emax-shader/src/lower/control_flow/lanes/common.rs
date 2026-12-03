//! Helpers shared by the stage two mask evaluator, proof and emitter, and by the hand path's
//! operand checks: register/operand classification, constant reading and the plain bitwise
//! opcode set.

use crate::error::ShaderError;
use crate::ir::{self, Reg};
use crate::isa::Operand;
use crate::lower::unsupported;

/// A vector compare, `v_cmp`/`v_cmpx`.
pub(super) fn is_compare(inst: &ir::Inst) -> bool {
    inst.name().starts_with("v_cmp")
}

/// A scalar or vector EXEC save/restore form.
pub(super) fn is_saveexec(inst: &ir::Inst) -> bool {
    inst.name().contains("saveexec")
}

/// A lane-mask register code: VCC (106/107) or EXEC (126/127).
pub(super) fn is_mask_code(code: u8) -> bool {
    matches!(code, 106 | 107 | 126 | 127)
}

/// A lane-mask register.
pub(crate) fn is_mask_register(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if is_mask_code(code))
}

/// A register-naming scalar operand, by the code [`Reg::S`] uses.
pub(super) fn operand_register(operand: Operand) -> Option<u8> {
    match operand {
        Operand::Sgpr(code) => Some(code),
        Operand::Vcc => Some(106),
        Operand::VccHi => Some(107),
        Operand::Exec => Some(126),
        Operand::ExecHi => Some(127),
        _ => None,
    }
}

/// The scalar source operands an instruction encodes.
pub(super) fn source_operands(inst: &ir::Inst) -> Result<Vec<Operand>, ShaderError> {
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

/// The 32-bit value a VALU source operand carries, when it is a constant.
pub(crate) fn constant_bits(operand: Operand) -> Option<u32> {
    match operand {
        Operand::Inline(value) => Some(value as u32),
        Operand::InlineF32(value) => Some(value.to_bits()),
        Operand::Literal(value) => Some(value),
        Operand::Null => Some(0),
        _ => None,
    }
}

/// The plain bitwise scalar forms the mask algebra is built from, on either width.
pub(super) fn is_bitwise(name: &str) -> bool {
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
