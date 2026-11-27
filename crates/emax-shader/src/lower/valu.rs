// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/lower.rs @ 4c60466140f4. Changes: the C3 vector ALU subset only, typed errors instead of `Why`, and `dx.op.tertiary.f32` (opcode 46, FMad) for `v_fma_f32`.

//! Vector ALU: moves, 32-bit arithmetic and logic, shifts, `v_mul_lo_u32`, the f32 arithmetic
//! and fused multiply-add, and the two integer/float conversions.
//!
//! `v_fma_f32` lowers to DXIL `dx.op.tertiary.f32` (opcode 46, FMad), whose contract is
//! `a * b + c`. RDNA2 drivers realise FMad as a fused `v_fma_f32`, so the result matches the
//! console there, but DXIL does not guarantee fusion: another driver may round the product and
//! the sum separately. C6 (NVIDIA) re-examines this (see the track C plan's follow-ups).

use crate::dxil::bitcode::{Attr, Bin, Cast};
use crate::error::ShaderError;
use crate::ir::{Inst, Reg};
use crate::isa::Operand;

use super::{Kind, Lowerer, unsupported};

pub(crate) fn lower(lowerer: &mut Lowerer, inst: &Inst) -> Result<(), ShaderError> {
    let dst = Reg::V(lowerer.field(inst, "VDST")? as u8);
    let (value, kind) = match inst.name() {
        "v_mov_b32" => {
            let typed = lowerer.typed(inst, source(inst, "SRC0")?)?;
            (typed.v, typed.kind)
        }
        "v_add_nc_u32" | "v_sub_nc_u32" | "v_and_b32" | "v_or_b32" | "v_xor_b32" => {
            let a = lowerer.operand(inst, source(inst, "SRC0")?, Kind::I32)?;
            let b = lowerer.operand(inst, vector(inst, "VSRC1")?, Kind::I32)?;
            let op = match inst.name() {
                "v_add_nc_u32" => Bin::Add,
                "v_sub_nc_u32" => Bin::Sub,
                "v_and_b32" => Bin::And,
                "v_or_b32" => Bin::Or,
                _ => Bin::Xor,
            };
            (lowerer.bin(op, a, b)?, Kind::I32)
        }
        "v_lshlrev_b32" | "v_lshrrev_b32" => {
            // The reversed forms read the shift from src0 and the value from src1.
            let shift = lowerer.operand(inst, source(inst, "SRC0")?, Kind::I32)?;
            let a = lowerer.operand(inst, vector(inst, "VSRC1")?, Kind::I32)?;
            let k31 = lowerer.m.i32(31);
            let shift = lowerer.bin(Bin::And, shift, k31)?;
            let op = if inst.name() == "v_lshlrev_b32" {
                Bin::Shl
            } else {
                Bin::LShr
            };
            (lowerer.bin(op, a, shift)?, Kind::I32)
        }
        "v_mul_lo_u32" => {
            let a = lowerer.operand(inst, source(inst, "SRC0")?, Kind::I32)?;
            let b = lowerer.operand(inst, source(inst, "SRC1")?, Kind::I32)?;
            (lowerer.bin(Bin::Mul, a, b)?, Kind::I32)
        }
        "v_add_f32" | "v_sub_f32" | "v_mul_f32" => {
            let a = lowerer.operand(inst, source(inst, "SRC0")?, Kind::F32)?;
            let b = lowerer.operand(inst, vector(inst, "VSRC1")?, Kind::F32)?;
            let op = match inst.name() {
                "v_add_f32" => Bin::Add,
                "v_sub_f32" => Bin::Sub,
                _ => Bin::Mul,
            };
            (lowerer.bin(op, a, b)?, Kind::F32)
        }
        "v_fma_f32" => {
            // AMD: dst = src0 * src1 + src2; DXIL FMad (opcode 46) is a * b + c.
            let a = lowerer.operand(inst, source(inst, "SRC0")?, Kind::F32)?;
            let b = lowerer.operand(inst, source(inst, "SRC1")?, Kind::F32)?;
            let c = lowerer.operand(inst, source(inst, "SRC2")?, Kind::F32)?;
            let f32t = lowerer.types.f32;
            let value = lowerer.op("tertiary.f32", Attr::ReadNone, f32t, 46, &[a, b, c])?;
            (value, Kind::F32)
        }
        "v_cvt_f32_u32" => {
            let a = lowerer.operand(inst, source(inst, "SRC0")?, Kind::I32)?;
            let f32t = lowerer.types.f32;
            let block = lowerer.block;
            (lowerer.m.cast(block, Cast::UiToFp, a, f32t)?, Kind::F32)
        }
        "v_cvt_u32_f32" => {
            let a = lowerer.operand(inst, source(inst, "SRC0")?, Kind::F32)?;
            let i32t = lowerer.types.i32;
            let block = lowerer.block;
            (lowerer.m.cast(block, Cast::FpToUi, a, i32t)?, Kind::I32)
        }
        _ => return Err(unsupported(inst)),
    };
    lowerer.define(inst, dst, value, kind)
}

/// A 9-bit VALU source.
fn source(inst: &Inst, name: &str) -> Result<Operand, ShaderError> {
    inst.instr
        .fields
        .source(name)
        .ok_or_else(|| unsupported(inst))
}

/// An 8-bit VALU source, always a VGPR.
fn vector(inst: &Inst, name: &str) -> Result<Operand, ShaderError> {
    inst.instr
        .fields
        .vector(name)
        .ok_or_else(|| unsupported(inst))
}

#[cfg(test)]
mod tests {
    use crate::generated::Opcode;
    use crate::isa::Instr;
    use crate::lower::test_support::*;

    /// AMD's `v_fma_f32 dst, src0, src1, src2` is `src0 * src1 + src2`; DXIL's FMad is
    /// `a * b + c`, so the operands keep their order.
    #[test]
    fn v_fma_f32_keeps_its_operand_order() {
        let instrs = vec![
            mov_v(0, 240), // 0.5
            mov_v(1, 242), // 1.0
            mov_v(2, 244), // 2.0
            vop3(Opcode::VFmaF32, 3, 256, 257, 258),
            // Store the result so the clean-up passes keep it.
            mov_v(4, 128),
            mov_v(5, 128),
            global(Opcode::GlobalStoreDword, 4, 3),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let built = built(&instrs, &iface());
        let fma = calls(&built.module, "dx.op.tertiary.f32");
        assert_eq!(fma.len(), 1, "one fused multiply-add");
        assert_eq!(i32_of(&built.module, fma[0][0]), Some(46), "FMad");
        assert_eq!(
            f32_bits(&built.module, fma[0][1]),
            Some(0x3f00_0000),
            "src0"
        );
        assert_eq!(
            f32_bits(&built.module, fma[0][2]),
            Some(0x3f80_0000),
            "src1"
        );
        assert_eq!(
            f32_bits(&built.module, fma[0][3]),
            Some(0x4000_0000),
            "src2"
        );
    }
}
