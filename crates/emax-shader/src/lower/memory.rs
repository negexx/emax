// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/lower.rs @ 4c60466140f4. Changes: title memory by address replaced with ADR 0003's window/offset split through the resource descriptor heap, and loads and stores annotated as raw UAVs.

//! Raw dword loads and stores: `global_load_dword` and `global_store_dword`.
//!
//! A `global_*` address is 64 bits. ADR 0003 splits it at 32: the high dword names the heap
//! window and indexes the resource descriptor heap, the low dword is the byte within it. The
//! host binds one raw `RWByteAddressBuffer` per window; every handle is annotated as a raw UAV
//! (a UAV can be read), so a load and a store on the same window share a descriptor.

use crate::dxil::bitcode::{Attr, Bin, Cast, pred};
use crate::error::ShaderError;
use crate::ir::{Inst, Reg};
use crate::isa::Operand;

use super::{Kind, Lowerer, unsupported};

pub(crate) fn lower(lowerer: &mut Lowerer, inst: &Inst) -> Result<(), ShaderError> {
    let addr = lowerer.field(inst, "ADDR")? as u8;
    let saddr = lowerer.field(inst, "SADDR")?;
    let offset = sign_extend(lowerer.field(inst, "OFFSET")?, 12);
    let (window, byte) = address(lowerer, inst, addr, saddr, offset)?;
    let handle = heap_handle(lowerer, window)?;
    let i32t = lowerer.types.i32;
    let element = lowerer.m.undef(i32t);
    let mask = lowerer.m.i8(1);
    let alignment = lowerer.m.i32(4);
    match inst.name() {
        "global_load_dword" => {
            let dst = lowerer.field(inst, "VDST")? as u8;
            let res_ret = lowerer.types.res_ret;
            let result = lowerer.op(
                "rawBufferLoad.i32",
                Attr::ReadOnly,
                res_ret,
                139,
                &[handle, byte, element, mask, alignment],
            )?;
            let block = lowerer.block;
            let value = lowerer.m.extract(block, result, 0)?;
            lowerer.define(inst, Reg::V(dst), value, Kind::I32)
        }
        "global_store_dword" => {
            let data = lowerer.field(inst, "DATA")? as u8;
            let value = match lowerer.read(inst, Reg::V(data)) {
                Some(value) => lowerer.fetch(inst, value, Kind::I32)?,
                None => return Err(unsupported(inst)),
            };
            let void = lowerer.types.void;
            lowerer.op(
                "rawBufferStore.i32",
                Attr::NoUnwind,
                void,
                140,
                &[
                    handle, byte, element, value, element, element, element, mask, alignment,
                ],
            )?;
            Ok(())
        }
        _ => Err(unsupported(inst)),
    }
}

/// The window (high 32 bits) and byte offset (low 32 bits) of the instruction's address.
fn address(
    lowerer: &mut Lowerer,
    inst: &Inst,
    addr: u8,
    saddr: u32,
    offset: i32,
) -> Result<(crate::dxil::bitcode::V, crate::dxil::bitcode::V), ShaderError> {
    let (mut lo, mut hi) = if saddr == 125 {
        // No SGPR base: the address is the VGPR pair v[ADDR:ADDR+1]. A pair starting at v255
        // would run past the register file, and `addr + 1` would wrap to v0.
        let hi_reg = addr.checked_add(1).ok_or(ShaderError::Malformed {
            pc: inst.pc,
            what: "the address pair starts at v255",
        })?;
        let lo = vector(lowerer, inst, Reg::V(addr))?;
        let hi = vector(lowerer, inst, Reg::V(hi_reg))?;
        (lo, hi)
    } else {
        let base = match crate::isa::scalar_operand(saddr) {
            Some(Operand::Sgpr(code)) => code,
            _ => return Err(unsupported(inst)),
        };
        // A 64-bit SGPR pair must start on an even register. `s105` is the highest code the
        // decoder names, and its high half would be `s106` (VCC), which the IR lists in `reads`
        // and the lowering would use silently as the window's high dword.
        if base % 2 != 0 {
            return Err(ShaderError::Malformed {
                pc: inst.pc,
                what: "an odd SGPR base for a global address (its high half would alias VCC)",
            });
        }
        let base_lo = scalar(lowerer, inst, Reg::S(base))?;
        let base_hi = scalar(lowerer, inst, Reg::S(base.wrapping_add(1)))?;
        let addend = vector(lowerer, inst, Reg::V(addr))?;
        let sum = lowerer.bin(Bin::Add, base_lo, addend)?;
        let carry = lowerer.m.cmp(lowerer.block, pred::IULT, sum, base_lo)?;
        let carry = lowerer
            .m
            .cast(lowerer.block, Cast::ZExt, carry, lowerer.types.i32)?;
        (sum, lowerer.bin(Bin::Add, base_hi, carry)?)
    };
    if offset != 0 {
        let (new_lo, new_hi) = add_offset(lowerer, lo, hi, offset)?;
        lo = new_lo;
        hi = new_hi;
    }
    Ok((hi, lo))
}

/// `lo`, `hi` plus the sign-extended instruction offset, with the carry or borrow.
fn add_offset(
    lowerer: &mut Lowerer,
    lo: crate::dxil::bitcode::V,
    hi: crate::dxil::bitcode::V,
    offset: i32,
) -> Result<(crate::dxil::bitcode::V, crate::dxil::bitcode::V), ShaderError> {
    let i32t = lowerer.types.i32;
    if offset > 0 {
        let k = lowerer.m.i32(offset as u32);
        let sum = lowerer.bin(Bin::Add, lo, k)?;
        let carry = lowerer.m.cmp(lowerer.block, pred::IULT, sum, lo)?;
        let carry = lowerer.m.cast(lowerer.block, Cast::ZExt, carry, i32t)?;
        Ok((sum, lowerer.bin(Bin::Add, hi, carry)?))
    } else {
        let k = lowerer.m.i32(offset.unsigned_abs());
        let sum = lowerer.bin(Bin::Sub, lo, k)?;
        let borrow = lowerer.m.cmp(lowerer.block, pred::IULT, lo, k)?;
        let borrow = lowerer.m.cast(lowerer.block, Cast::ZExt, borrow, i32t)?;
        Ok((sum, lowerer.bin(Bin::Sub, hi, borrow)?))
    }
}

/// A raw-UAV handle for heap window `index`, allowed to differ between lanes.
///
/// C5: `index` is the high 32 bits of a title's global address, so the title controls it and it
/// is unbounded — a pointer such as `0x200_xxxx_xxxx` indexes past the descriptor heap the host
/// binds. That is undefined behaviour in SM 6.6 and removes the device on AMD. The host must
/// bound the window to the heap it binds, or the shader must clamp it to a null descriptor,
/// before any title runs.
fn heap_handle(
    lowerer: &mut Lowerer,
    index: crate::dxil::bitcode::V,
) -> Result<crate::dxil::bitcode::V, ShaderError> {
    let sampler = lowerer.m.bool(false);
    let nonuniform = lowerer.m.bool(true);
    let handle = lowerer.types.handle;
    let handle = lowerer.op(
        "createHandleFromHeap",
        Attr::ReadNone,
        handle,
        218,
        &[index, sampler, nonuniform],
    )?;
    lowerer.annotate(handle, 11 | 0x1000, 0)
}

fn vector(
    lowerer: &mut Lowerer,
    inst: &Inst,
    reg: Reg,
) -> Result<crate::dxil::bitcode::V, ShaderError> {
    match lowerer.read(inst, reg) {
        Some(value) => lowerer.fetch(inst, value, Kind::I32),
        None => Err(unsupported(inst)),
    }
}

fn scalar(
    lowerer: &mut Lowerer,
    inst: &Inst,
    reg: Reg,
) -> Result<crate::dxil::bitcode::V, ShaderError> {
    match lowerer.read(inst, reg) {
        Some(value) => lowerer.fetch(inst, value, Kind::I32),
        None => Err(unsupported(inst)),
    }
}

/// A 12-bit global offset, sign-extended.
fn sign_extend(value: u32, width: u32) -> i32 {
    let shift = 32 - width;
    ((value << shift) as i32) >> shift
}

#[cfg(test)]
mod tests {
    use super::address;
    use crate::error::ShaderError;
    use crate::generated::Opcode;
    use crate::isa::Instr;
    use crate::lower::{Kind, Lowerer, Typed, test_support::*};

    /// The address's high 32 bits index the descriptor heap; its low 32 bits are the byte
    /// offset (`rawBufferLoad`/`rawBufferStore` c0).
    #[test]
    fn global_addresses_split_into_window_and_offset() {
        let instrs = vec![
            mov_v(2, 144), // lo = 16
            mov_v(3, 131), // hi/window = 3
            global(Opcode::GlobalLoadDword, 2, 4),
            global(Opcode::GlobalStoreDword, 2, 4),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let built = built(&instrs, &iface());
        let loads = calls(&built.module, "dx.op.rawBufferLoad.i32");
        assert_eq!(loads.len(), 1, "one load");
        let load = &loads[0];
        assert_eq!(i32_of(&built.module, load[0]), Some(139), "RawBufferLoad");
        assert_eq!(
            i32_of(&built.module, load[2]),
            Some(16),
            "the offset is the address's low 32 bits"
        );
        assert_eq!(
            heap_index(&built.module, load[1]),
            Some(3),
            "the heap index is the address's high 32 bits"
        );
        let stores = calls(&built.module, "dx.op.rawBufferStore.i32");
        assert_eq!(stores.len(), 1, "one store");
        assert_eq!(
            i32_of(&built.module, stores[0][0]),
            Some(140),
            "RawBufferStore"
        );
    }

    #[test]
    fn a_carried_offset_moves_the_window() {
        // lo + 4 wraps, so the window is the address's high word plus one.
        let instrs = vec![
            literal_s_mov(0, 0xffff_ffff),
            literal_s_mov(1, 3),
            mov_v(2, 0), // v2 = s0
            mov_v(3, 1), // v3 = s1
            with(
                Opcode::GlobalLoadDword,
                &[("ADDR", 2), ("VDST", 4), ("SADDR", 125), ("OFFSET", 4)],
            ),
            global(Opcode::GlobalStoreDword, 2, 4),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let built = built(&instrs, &iface());
        let loads = calls(&built.module, "dx.op.rawBufferLoad.i32");
        assert_eq!(loads.len(), 1, "one load");
        assert_eq!(
            i32_of(&built.module, loads[0][2]),
            Some(3),
            "the wrapped offset"
        );
        assert_eq!(
            heap_index(&built.module, loads[0][1]),
            Some(4),
            "the carry moved the window"
        );
    }

    #[test]
    fn a_v255_address_pair_is_refused() {
        // `v[255:256]` runs past a 256-dword register file, and `addr + 1` wraps to `v0`. With
        // `v0` also in the instruction's reads (as the stored data), a wrap silently reads it.
        let instruction = with(
            Opcode::GlobalStoreDword,
            &[("ADDR", 255), ("DATA", 0), ("SADDR", 125), ("OFFSET", 0)],
        );
        let inst = crate::ir::Inst {
            pc: 2,
            instr: instruction,
            reads: vec![
                (crate::ir::Reg::V(255), crate::ir::Value(1)),
                (crate::ir::Reg::V(0), crate::ir::Value(2)),
            ],
            writes: Vec::new(),
            exec_mask: Vec::new(),
            preserved: Vec::new(),
        };
        let mut lowerer = Lowerer::new(&iface());
        // Both halves have a value, so the old `wrapping_add` returned `Ok` with `v0` as the
        // high half rather than failing on a missing register.
        let zero = lowerer.m.i32(0);
        for value in [1, 2] {
            lowerer.values.insert(
                crate::ir::Value(value),
                Typed {
                    v: zero,
                    kind: Kind::I32,
                },
            );
        }
        assert!(
            matches!(
                address(&mut lowerer, &inst, 255, 125, 0),
                Err(ShaderError::Malformed {
                    pc: 2,
                    what: "the address pair starts at v255"
                })
            ),
            "the pair must be refused, not wrapped to v0"
        );
    }

    #[test]
    fn an_odd_sgpr_base_is_refused() {
        // `s105` is the last SGPR the decoder names; its high half is `s106` (VCC). The IR lists
        // it in `reads` (`105 + 2 <= 128`), so without this refusal the lowering would take VCC
        // as the window's high dword.
        let instruction = with(
            Opcode::GlobalLoadDword,
            &[("ADDR", 2), ("VDST", 4), ("SADDR", 105), ("OFFSET", 0)],
        );
        let inst = crate::ir::Inst {
            pc: 7,
            instr: instruction,
            reads: vec![
                (crate::ir::Reg::V(2), crate::ir::Value(1)),
                (crate::ir::Reg::S(105), crate::ir::Value(2)),
                (crate::ir::Reg::S(106), crate::ir::Value(3)),
            ],
            writes: vec![(crate::ir::Reg::V(4), crate::ir::Value(4))],
            exec_mask: Vec::new(),
            preserved: Vec::new(),
        };
        let mut lowerer = Lowerer::new(&iface());
        assert!(
            matches!(
                address(&mut lowerer, &inst, 2, 105, 0),
                Err(ShaderError::Malformed {
                    pc: 7,
                    what: "an odd SGPR base for a global address (its high half would alias VCC)"
                })
            ),
            "an odd base must be refused, not read VCC"
        );
    }
}
