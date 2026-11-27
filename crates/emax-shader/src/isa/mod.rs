//! RDNA2 instructions: operand fields, decoding and encoding.
//!
//! [`decode_one`] turns the dwords at one program counter into an [`Instr`]; [`encode`] is its
//! inverse. [`Fields`] carries the instruction's operand fields as values, not as raw words,
//! so a test can build a program field by field and the round trip is checked, not presumed.
//!
//! Two kinds of field are structural and are not part of [`Fields`]: `ENCODING` is implied by
//! [`Instr::encoding`], `OP` by [`Instr::opcode`], and a field whose bits the encoding's
//! identifier pattern fixes (`SEG` in the three FLAT encodings) by the encoding itself.
//! [`encode`] derives them and writes them back; [`decode_one`] reads them to select the
//! opcode. Every other field of the generated layout is stored, including `LITERAL`, and is
//! reachable with [`Fields::get`], [`Fields::iter`] or the typed [`Fields::scalar`],
//! [`Fields::vector`] and [`Fields::source`] helpers.

mod decode;
mod encode;
pub mod sp3;

use crate::generated::{Encoding, FieldSpec, Opcode};

pub(crate) use decode::{Flow, flow_of};
pub use decode::{Program, decode_one, decode_program};
pub use encode::encode;

/// One decoded instruction.
///
/// `len` is the number of dwords the instruction occupies, including an inline literal and the
/// extra address dwords of an NSA image operation. `fields` must have been built for
/// `encoding`; [`Instr::new`] and [`Instr::canonical`] keep them consistent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instr {
    pub opcode: Opcode,
    pub encoding: Encoding,
    pub fields: Fields,
    pub len: u8,
}

impl Instr {
    /// An instruction in `encoding` with every operand field zero.
    pub fn new(opcode: Opcode, encoding: Encoding) -> Self {
        Self {
            opcode,
            encoding,
            fields: Fields::new(encoding),
            len: encoding.words(),
        }
    }

    /// An instruction in the encoding the tables call canonical for `opcode`, with every
    /// operand field zero. This is what the round-trip test and hand-written test programs
    /// start from.
    pub fn canonical(opcode: Opcode) -> Self {
        Self::new(opcode, opcode.info().encoding)
    }
}

/// A source or destination operand after its field value has been interpreted.
///
/// The scalar register numbering is AMD's: 0-105 are `s0`-`s105`, 106/107 `vcc_lo`/`vcc_hi`,
/// 108-123 `ttmp0`-`ttmp15`, 124 `m0`, 125 `null`, 126/127 `exec_lo`/`exec_hi`. The 9-bit VALU
/// source fields put SGPRs at 0-127, inline constants at 128-208 and 240-248, the special
/// values at 251-254, the literal marker at 255 and VGPRs at 256-511.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Operand {
    Sgpr(u8),
    Vgpr(u8),
    Ttmp(u8),
    Vcc,
    VccHi,
    VccZ,
    Exec,
    ExecHi,
    ExecZ,
    Scc,
    M0,
    Null,
    Inline(i32),
    InlineF32(f32),
    Literal(u32),
}

/// The operand fields of one instruction, in the generated layout's order.
///
/// The structural fields are omitted: `ENCODING` and `OP`, and any field whose bits the
/// encoding's identifier fixes (`SEG` in the three FLAT encodings). [`Instr::encoding`] and
/// [`Instr::opcode`] carry them. A field whose ranges are split across dwords is stored as one
/// value, concatenated in the XML's `Range Order` (least-significant chunk first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fields {
    encoding: Encoding,
    values: Box<[u32]>,
}

impl Fields {
    /// Every operand field of `encoding`, zeroed.
    pub fn new(encoding: Encoding) -> Self {
        let count = operand_fields(encoding).count();
        Self {
            encoding,
            values: vec![0; count].into_boxed_slice(),
        }
    }

    /// The encoding whose layout names these fields.
    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// The value of the operand field `name`, or `None` when the layout has no such operand
    /// field. `OP` and `ENCODING` are structural and are not stored.
    pub fn get(&self, name: &str) -> Option<u32> {
        self.index(name).map(|index| self.values[index])
    }

    /// Sets the operand field `name`, truncating `value` to the field's width.
    ///
    /// Returns `false` when the layout has no such operand field. A value that does not fit is
    /// masked rather than refused, because [`encode`] is infallible and a caller that
    /// over-fills a field made a representation error, not an encoding error.
    pub fn set(&mut self, name: &str, value: u32) -> bool {
        let Some((index, field)) = self.index_and_field(name) else {
            return false;
        };
        self.values[index] = truncate(value, field_width(field));
        true
    }

    /// The inline literal, in the encodings that carry one.
    pub fn literal(&self) -> Option<u32> {
        self.get("LITERAL")
    }

    /// Sets the inline literal and the source-field marker the literal form requires.
    ///
    /// The `*_INST_LITERAL` forms of SOP1/SOP2/SOPC/VOP1/VOPC/VOP3/VOP3P use a source field
    /// set to `0xff` to mark where the literal is consumed. This sets that marker when the
    /// layout declares a positive `== 0xff` condition, unless the caller has already marked a
    /// source. Forms whose literal is a separate operand (`v_fmamk`/`v_fmaak`,
    /// `s_setreg_imm32_b32`) declare `default` and are left untouched.
    pub fn set_literal(&mut self, value: u32) -> bool {
        if !self.set("LITERAL", value) {
            return false;
        }
        let spec = self.encoding.spec();
        let Some(condition) = literal_marker_condition(spec) else {
            return true;
        };
        if literal_marker_present(spec, self) {
            return true;
        }
        for selector in condition.selectors {
            if !selector.exclude {
                if let Some(&first) = selector.values.first() {
                    self.set(selector.field, first);
                }
            }
        }
        true
    }

    /// Every operand field, in the generated layout's order.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, u32)> + '_ {
        operand_fields(self.encoding)
            .map(|field| field.name)
            .zip(self.values.iter().copied())
    }

    /// Reads `name` as a scalar source or destination code.
    pub fn scalar(&self, name: &str) -> Option<Operand> {
        self.get(name).and_then(scalar_operand)
    }

    /// Reads `name` as an 8-bit VGPR field.
    pub fn vector(&self, name: &str) -> Option<Operand> {
        self.get(name).map(|reg| Operand::Vgpr(reg as u8))
    }

    /// Reads `name` as a 9-bit VALU source field, substituting this instruction's literal for
    /// the literal marker.
    pub fn source(&self, name: &str) -> Option<Operand> {
        self.get(name)
            .and_then(|code| source_operand(code, self.literal().unwrap_or(0)))
    }

    /// The fields, read from the instruction's dwords.
    pub(crate) fn from_words(encoding: Encoding, words: &[u32]) -> Self {
        let values = operand_fields(encoding)
            .map(|field| read_field(words, field))
            .collect::<Vec<_>>();
        Self {
            encoding,
            values: values.into_boxed_slice(),
        }
    }

    /// The field value at `index`, or zero when the caller's `Fields` belongs to a different
    /// encoding.
    pub(crate) fn value(&self, index: usize) -> u32 {
        self.values.get(index).copied().unwrap_or(0)
    }

    fn index(&self, name: &str) -> Option<usize> {
        operand_fields(self.encoding).position(|field| field.name == name)
    }

    fn index_and_field(&self, name: &str) -> Option<(usize, &'static FieldSpec)> {
        operand_fields(self.encoding)
            .enumerate()
            .find(|(_, field)| field.name == name)
    }
}

fn operand_fields(encoding: Encoding) -> impl Iterator<Item = &'static FieldSpec> {
    let mask = encoding.spec().mask;
    encoding.spec().fields.iter().filter(move |field| {
        !matches!(field.name, "OP" | "ENCODING") && !overlaps_identifier(field, mask)
    })
}

/// A field whose bits are part of the encoding's identifier pattern (`SEG` in the three FLAT
/// encodings) is structural: [`Instr::encoding`] carries it and [`encode`] takes it from the
/// matching identifier.
fn overlaps_identifier(field: &FieldSpec, mask: &[u32]) -> bool {
    field.ranges.iter().any(|range| {
        (0..u32::from(range.width)).any(|bit| {
            let absolute = u32::from(range.offset) + bit;
            mask.get((absolute / 32) as usize)
                .is_some_and(|word| (word >> (absolute % 32)) & 1 == 1)
        })
    })
}

/// The condition that marks a literal in a source field, if this encoding has one. Encodings
/// with a `default` condition carry the literal as a separate operand or always, so their
/// source fields are authoritative and must not be overwritten.
pub(crate) fn literal_marker_condition(
    spec: &crate::generated::EncodingSpec,
) -> Option<&'static crate::generated::Condition> {
    if spec
        .conditions
        .iter()
        .any(|condition| condition.name == "default")
    {
        return None;
    }
    spec.conditions.iter().find(|condition| {
        condition.selectors.iter().any(|selector| {
            !selector.exclude && selector.values.len() == 1 && selector.values[0] == 0xff
        })
    })
}

/// Whether a source field of `fields` already holds a marker value from any declared condition.
pub(crate) fn literal_marker_present(
    spec: &crate::generated::EncodingSpec,
    fields: &Fields,
) -> bool {
    spec.conditions
        .iter()
        .flat_map(|condition| condition.selectors)
        .any(|selector| {
            !selector.exclude
                && fields
                    .get(selector.field)
                    .is_some_and(|value| selector.values.contains(&value))
        })
}

fn field_width(field: &FieldSpec) -> u32 {
    field
        .ranges
        .iter()
        .map(|range| u32::from(range.width))
        .sum()
}

fn truncate(value: u32, width: u32) -> u32 {
    if width >= 32 {
        value
    } else {
        value & ((1u32 << width) - 1)
    }
}

/// Reads an operand code as a scalar or constant operand, without the 9-bit VALU source range.
///
/// Crate-visible because the SP3 disassembler prints register-pair bases whose field holds the
/// base code divided by two or four (`SBASE`, `SRSRC`, `SSAMP`), which no [`Fields`] accessor can
/// scale.
pub(crate) fn scalar_operand(code: u32) -> Option<Operand> {
    Some(match code {
        0..=105 => Operand::Sgpr(code as u8),
        106 => Operand::Vcc,
        107 => Operand::VccHi,
        108..=123 => Operand::Ttmp((code - 108) as u8),
        124 => Operand::M0,
        125 => Operand::Null,
        126 => Operand::Exec,
        127 => Operand::ExecHi,
        128..=192 => Operand::Inline(code as i32 - 128),
        193..=208 => Operand::Inline(-((code as i32) - 192)),
        240..=248 => Operand::InlineF32(INLINE_F32[(code - 240) as usize]),
        251 => Operand::VccZ,
        252 => Operand::ExecZ,
        253 => Operand::Scc,
        _ => return None,
    })
}

/// Reads a 9-bit VALU source code, substituting `literal` for the literal marker `0xff`.
///
/// Crate-visible for the same reason as [`scalar_operand`]: an SDWA source's `S0`/`S1` bit
/// selects between a VGPR and a scalar code, so the code is assembled here rather than read from
/// one field.
pub(crate) fn source_operand(code: u32, literal: u32) -> Option<Operand> {
    match code {
        0..=254 => scalar_operand(code),
        255 => Some(Operand::Literal(literal)),
        256..=511 => Some(Operand::Vgpr((code - 256) as u8)),
        _ => None,
    }
}

const INLINE_F32: [f32; 9] = [
    0.5,
    -0.5,
    1.0,
    -1.0,
    2.0,
    -2.0,
    4.0,
    -4.0,
    std::f32::consts::FRAC_1_PI / 2.0,
];

/// Reads a field whose ranges are listed least-significant chunk first.
pub(crate) fn read_field(words: &[u32], field: &FieldSpec) -> u32 {
    let mut value = 0u64;
    let mut shift = 0;
    for range in field.ranges {
        let bits = read_bits(words, u32::from(range.offset), u32::from(range.width));
        value |= u64::from(bits) << shift;
        shift += u32::from(range.width);
    }
    value as u32
}

/// Writes a field whose ranges are listed least-significant chunk first.
pub(crate) fn write_field(words: &mut [u32], field: &FieldSpec, value: u32) {
    let mut shift = 0;
    for range in field.ranges {
        let width = u32::from(range.width);
        let bits = if width >= 32 {
            value >> shift
        } else {
            (value >> shift) & ((1u32 << width) - 1)
        };
        write_bits(words, u32::from(range.offset), width, bits);
        shift += width;
    }
}

fn read_bits(words: &[u32], offset: u32, width: u32) -> u32 {
    let mut value = 0u64;
    for bit in 0..width {
        let absolute = offset + bit;
        let Some(word) = words.get((absolute / 32) as usize) else {
            continue;
        };
        value |= u64::from((word >> (absolute % 32)) & 1) << bit;
    }
    value as u32
}

fn write_bits(words: &mut [u32], offset: u32, width: u32, value: u32) {
    for bit in 0..width {
        let absolute = offset + bit;
        let Some(word) = words.get_mut((absolute / 32) as usize) else {
            continue;
        };
        let mask = 1u32 << (absolute % 32);
        if (value >> bit) & 1 == 1 {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }
}
