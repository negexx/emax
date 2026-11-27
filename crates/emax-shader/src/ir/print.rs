//! The text form of an SSA function, for diagnostics and `insta` snapshots.
//!
//! One line per block, phi, instruction and exit. An instruction's operands are AMD's SP3 text
//! ([`crate::isa::sp3::disassemble`]); the SSA values it sees and defines follow as
//! `reads[...]`, `exec[...]`, `preserved[...]` and `writes[...]` lists, so a snapshot shows the
//! renaming and not only the machine code.

use std::fmt::Write as _;

use super::{EXEC, Exit, Function, Reg, VCC, Value};
use crate::isa::sp3;

/// The function as text: a header, its inputs, then each block in index order.
pub fn print(f: &Function) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "function {} vgprs={}",
        if f.wave64 { "wave64" } else { "wave32" },
        f.vgprs
    );
    if f.inputs.is_empty() {
        out.push_str("inputs: none\n");
    } else {
        out.push_str("inputs:\n");
        for (reg, value) in &f.inputs {
            let _ = writeln!(out, "  {} = {}", value_text(*value), reg_text(*reg));
        }
    }
    for (index, block) in f.blocks.iter().enumerate() {
        let preds: Vec<String> = block.preds.iter().map(usize::to_string).collect();
        let _ = writeln!(
            out,
            "block {index} pc={} preds=[{}]",
            block.pc,
            preds.join(" ")
        );
        for phi in &block.phis {
            let args: Vec<String> = phi.args.iter().map(|v| value_text(*v)).collect();
            let _ = writeln!(
                out,
                "  phi {} {} <- [{}]",
                reg_text(phi.reg),
                value_text(phi.value),
                args.join(" ")
            );
        }
        for inst in &block.insts {
            let _ = write!(out, "  {}", sp3::disassemble_at(&inst.instr, inst.pc));
            pairs(&mut out, "reads", &inst.reads);
            pairs(&mut out, "exec", &inst.exec_mask);
            pairs(&mut out, "preserved", &inst.preserved);
            pairs(&mut out, "writes", &inst.writes);
            out.push('\n');
        }
        match block.exit {
            Exit::Jump(target) => {
                let _ = writeln!(out, "  exit jump {target}");
            }
            Exit::Branch { taken, not_taken } => {
                let _ = writeln!(out, "  exit branch taken={taken} not_taken={not_taken}");
            }
            Exit::End => out.push_str("  exit end\n"),
            Exit::Indirect => out.push_str("  exit indirect\n"),
        }
    }
    out
}

fn pairs(out: &mut String, name: &str, registers: &[(Reg, Value)]) {
    if registers.is_empty() {
        return;
    }
    let list: Vec<String> = registers
        .iter()
        .map(|(reg, value)| format!("{}={}", reg_text(*reg), value_text(*value)))
        .collect();
    let _ = write!(out, " {name}[{}]", list.join(" "));
}

fn value_text(value: Value) -> String {
    format!("%{}", value.0)
}

fn reg_text(reg: Reg) -> String {
    match reg {
        Reg::S(code) => match code {
            VCC => "vcc_lo".to_owned(),
            107 => "vcc_hi".to_owned(),
            EXEC => "exec_lo".to_owned(),
            127 => "exec_hi".to_owned(),
            124 => "m0".to_owned(),
            108..=123 => format!("ttmp{}", code - 108),
            code => format!("s{code}"),
        },
        Reg::Scc => "scc".to_owned(),
        Reg::V(reg) => format!("v{reg}"),
    }
}
