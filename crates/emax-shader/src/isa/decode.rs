// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later),
// crates/victory-shader/src/gfx10/mod.rs @ 4c60466140f4. Changes: rewritten against the
// generated AMD-XML tables, dword program counters, typed DecodeError.

//! Decodes RDNA2 instructions by following control flow from dword 0.
//!
//! Compilers put constant tables and other data in the code region after the program's
//! branches, so a linear sweep would decode data as instructions. Like VIctory's GFX10
//! decoder, [`decode_program`] starts at 0, follows branch targets and fall-through, skips the
//! inline data a branch jumps over, and resolves the compiler's far-jump form
//! (`s_getpc_b64` / `s_add_u32` / `s_setpc_b64`).

use std::collections::BTreeMap;

use super::{Fields, Instr, read_field};
use crate::error::DecodeError;
use crate::generated::{Encoding, EncodingSpec, Opcode, OpcodeEntry};

/// Every instruction reachable from dword 0, keyed by its dword program counter.
///
/// A path that ends at an indirect branch whose target is not statically known is **omitted**
/// from `instrs` past that branch; `omitted` lists the dword PCs of those branches, sorted. A
/// pass that needs the whole program (Task 9's lowering) must refuse a program whose `omitted`
/// list is non-empty rather than compile a partial one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub instrs: BTreeMap<usize, Instr>,
    pub omitted: Vec<usize>,
}

impl Program {
    /// The dword PCs of indirect branches whose targets could not be resolved.
    pub fn indirect_branches(&self) -> impl Iterator<Item = usize> + '_ {
        self.omitted.iter().copied()
    }
}

/// Decodes the one instruction at `code[pc..]`.
///
/// An encoding is accepted only when its identifier pattern matches every dword, its
/// declared condition holds, and its opcode table selects an instruction whose own condition
/// holds. A condition name the encoding does not declare imposes no constraint: that is the
/// only reading under which `ENC_FLAT_GLBL`, `ENC_FLAT_SCRATCH` (which declare no conditions)
/// and the three `ENC_VOP3` rows naming an unlisted condition can ever decode.
pub fn decode_one(code: &[u32], pc: usize) -> Result<Instr, DecodeError> {
    let Some(&first) = code.get(pc) else {
        return Err(DecodeError::Truncated { pc });
    };
    let mut truncated = false;
    for &encoding in Encoding::ALL {
        let spec = encoding.spec();
        if !spec
            .identifiers
            .iter()
            .any(|identifier| identifier_matches_first(spec, identifier, first))
        {
            continue;
        }
        let length = usize::from(spec.words);
        if pc + length > code.len() {
            truncated = true;
            continue;
        }
        let words = &code[pc..pc + length];
        if !spec
            .identifiers
            .iter()
            .any(|identifier| identifier_matches(identifier, spec.mask, words))
        {
            continue;
        }
        if !conditions_hold(spec, words) {
            continue;
        }
        let bits = opcode_value(spec, words);
        let Some(entry) = encoding
            .opcodes()
            .iter()
            .find(|entry| entry.opcode_bits == bits)
        else {
            continue;
        };
        if !entry_conditions_hold(spec, entry, words) {
            continue;
        }
        return Ok(Instr {
            opcode: entry.opcode,
            encoding,
            fields: Fields::from_words(encoding, words),
            len: spec.words,
        });
    }
    if truncated {
        Err(DecodeError::Truncated { pc })
    } else {
        Err(DecodeError::UnknownOpcode { pc, word: first })
    }
}

/// Every instruction reachable from dword 0 through branches and calls.
///
/// A path that runs off the end of the code without `s_endpgm` is [`DecodeError::Truncated`];
/// an indirect branch without a statically known target ends its path and its PC is recorded in
/// [`Program::omitted`].
pub fn decode_program(code: &[u32]) -> Result<Program, DecodeError> {
    let mut instrs = BTreeMap::new();
    let mut omitted = Vec::new();
    let mut pending = vec![0usize];
    while let Some(mut pc) = pending.pop() {
        loop {
            if instrs.contains_key(&pc) {
                break;
            }
            if pc >= code.len() {
                return Err(DecodeError::Truncated { pc });
            }
            let instr = decode_one(code, pc)?;
            let next = pc + usize::from(instr.len);
            let flow = flow_of(&instr, pc, next, code.len(), &instrs)?;
            instrs.insert(pc, instr);
            match flow {
                Flow::Stop => break,
                Flow::Omit => {
                    omitted.push(pc);
                    break;
                }
                Flow::Next => {
                    if next >= code.len() {
                        return Err(DecodeError::Truncated { pc });
                    }
                    pc = next;
                }
                Flow::Jump(target) => pc = target,
                Flow::Branch(target) => {
                    if next >= code.len() {
                        return Err(DecodeError::Truncated { pc });
                    }
                    pending.push(target);
                    pc = next;
                }
            }
        }
    }
    omitted.sort_unstable();
    Ok(Program { instrs, omitted })
}

/// Where execution goes after an instruction.
///
/// Crate-visible so [`build`](crate::ir::build) cuts blocks on exactly the flow the decoder
/// followed, rather than re-deriving it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Next,
    /// The end of the program.
    Stop,
    /// An indirect branch whose target is not statically known; the path ends and its PC is
    /// recorded in [`Program::omitted`].
    Omit,
    Jump(usize),
    /// Conditional, or a call that returns: both the target and the fall-through are code.
    Branch(usize),
}

pub(crate) fn flow_of(
    instr: &Instr,
    pc: usize,
    next: usize,
    len: usize,
    instrs: &BTreeMap<usize, Instr>,
) -> Result<Flow, DecodeError> {
    let info = instr.opcode.info();
    if info.is_program_terminator() {
        return Ok(Flow::Stop);
    }
    if info.is_indirect_branch() {
        if instr.opcode == Opcode::SSetpcB64 {
            if let Some(target) = far_jump(instrs, pc, instr, len)? {
                return Ok(Flow::Jump(target));
            }
        }
        return Ok(match instr.opcode {
            // These end the program or halt it; they need no target.
            Opcode::SCodeEnd | Opcode::STrap => Flow::Stop,
            // `s_swappc_b64`, `s_rfe_b64` and an unresolved `s_setpc_b64` jump through a
            // register: the rest of the program is not statically known.
            _ => Flow::Omit,
        });
    }
    if info.is_branch() {
        let Some(target) = branch_target(instr, pc, next, len)? else {
            return Ok(Flow::Stop);
        };
        if info.is_conditional_branch() || instr.opcode == Opcode::SCallB64 {
            return Ok(Flow::Branch(target));
        }
        return Ok(Flow::Jump(target));
    }
    Ok(Flow::Next)
}

/// The branch's target, relative to the instruction after it. `None` when the instruction has
/// no `SIMM16` field (a table inconsistency, not a decodable instruction).
fn branch_target(
    instr: &Instr,
    pc: usize,
    next: usize,
    len: usize,
) -> Result<Option<usize>, DecodeError> {
    let Some(simm) = instr.fields.get("SIMM16") else {
        return Ok(None);
    };
    let delta = i64::from(simm as u16 as i16);
    let target = next as i64 + delta;
    if target < 0 || target >= len as i64 {
        return Err(DecodeError::BranchOutOfRange { pc, target });
    }
    Ok(Some(target as usize))
}

/// Resolves the compiler's far jump, emitted beyond a branch's reach:
/// `s_getpc_b64 s[n:n+1]`, `s_add_u32|s_sub_u32 s[n], s[n], literal`, carry,
/// `s_setpc_b64 s[n:n+1]`, looking back over the straight-line run just decoded. Any other
/// `s_setpc_b64` gives `None` (a handover through registers, for example).
///
/// `s_getpc_b64` yields the **byte** address of the instruction after it, and the compiler's
/// `s_add_u32` literal is a **byte** delta, so the delta is divided by four before it is added
/// to this decoder's dword PC. A non-multiple is not a dword target and is left unresolved.
fn far_jump(
    instrs: &BTreeMap<usize, Instr>,
    setpc_pc: usize,
    setpc: &Instr,
    len: usize,
) -> Result<Option<usize>, DecodeError> {
    let Some(n) = setpc.fields.get("SSRC0") else {
        return Ok(None);
    };
    let mut delta: Option<i64> = None;
    let mut at = setpc_pc;
    for _ in 0..4 {
        let Some((&prev_pc, prev)) = instrs.range(..at).next_back() else {
            break;
        };
        if prev_pc + usize::from(prev.len) != at {
            break;
        }
        match prev.opcode {
            Opcode::SAddU32 | Opcode::SSubU32 if delta.is_none() => {
                let sdst = prev.fields.get("SDST");
                let ssrc0 = prev.fields.get("SSRC0");
                let ssrc1 = prev.fields.get("SSRC1");
                if sdst == Some(n) && ssrc0 == Some(n) && ssrc1 == Some(0xff) {
                    let literal = i64::from(prev.fields.literal().unwrap_or(0) as i32);
                    delta = Some(if prev.opcode == Opcode::SAddU32 {
                        literal
                    } else {
                        -literal
                    });
                }
            }
            Opcode::SGetpcB64 => {
                if prev.fields.get("SDST") != Some(n) {
                    break;
                }
                let Some(delta) = delta else {
                    break;
                };
                if delta % 4 != 0 {
                    return Ok(None);
                }
                // `s_getpc_b64` yields the byte address of the instruction after it; in dwords
                // that is `prev_pc + prev.len`.
                let target = prev_pc as i64 + i64::from(prev.len) + delta / 4;
                if target < 0 || target >= len as i64 {
                    return Err(DecodeError::BranchOutOfRange {
                        pc: setpc_pc,
                        target,
                    });
                }
                return Ok(Some(target as usize));
            }
            _ => {}
        }
        at = prev_pc;
    }
    Ok(None)
}

fn identifier_matches_first(spec: &EncodingSpec, identifier: &[u32], first: u32) -> bool {
    match (identifier.first(), spec.mask.first()) {
        (Some(pattern), Some(mask)) => first & mask == pattern & mask,
        _ => false,
    }
}

fn identifier_matches(identifier: &[u32], mask: &[u32], words: &[u32]) -> bool {
    identifier.len() == words.len()
        && identifier
            .iter()
            .zip(mask)
            .zip(words)
            .all(|((pattern, mask), word)| word & mask == pattern & mask)
}

/// The encoding's conditions are a disjunction; an encoding that declares none imposes no
/// constraint on top of its identifier.
fn conditions_hold(spec: &EncodingSpec, words: &[u32]) -> bool {
    spec.conditions.is_empty()
        || spec
            .conditions
            .iter()
            .any(|condition| selectors_hold(spec, condition.selectors, words))
}

fn entry_conditions_hold(spec: &EncodingSpec, entry: &OpcodeEntry, words: &[u32]) -> bool {
    // The generator rejects a row with no condition, so this is a table invariant; failing
    // loudly in debug builds beats silently making the opcode undecodable.
    debug_assert!(
        !entry.conditions.is_empty(),
        "{} entry {:#x} names no condition",
        spec.xml_name,
        entry.opcode_bits
    );
    entry.conditions.is_empty()
        || entry
            .conditions
            .iter()
            .any(|name| condition_named_holds(spec, name, words))
}

/// A condition the encoding does not declare imposes no constraint (see [`decode_one`]).
fn condition_named_holds(spec: &EncodingSpec, name: &str, words: &[u32]) -> bool {
    spec.conditions
        .iter()
        .find(|condition| condition.name == name)
        .is_none_or(|condition| selectors_hold(spec, condition.selectors, words))
}

fn selectors_hold(
    spec: &EncodingSpec,
    selectors: &[crate::generated::Selector],
    words: &[u32],
) -> bool {
    selectors.iter().all(|selector| {
        let value = match spec.field(selector.field) {
            Some(field) => read_field(words, field),
            None => return false,
        };
        let present = selector.values.contains(&value);
        present != selector.exclude
    })
}

/// The value of the encoding's `OP` field; an encoding without one (`ENC_EXP`) keys its table
/// on a single `<Opcode>` value.
fn opcode_value(spec: &EncodingSpec, words: &[u32]) -> u32 {
    match spec.field("OP") {
        Some(field) => read_field(words, field),
        None => 0,
    }
}
