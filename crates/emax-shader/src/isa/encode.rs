//! Encodes an instruction back to RDNA2 dwords.

use super::{Instr, write_field};
use crate::generated::{Encoding, EncodingSpec, Opcode};

/// The instruction's dwords, including its literal or NSA address dwords.
///
/// The `OP` and `ENCODING` bits are derived from [`Instr::opcode`] and [`Instr::encoding`];
/// the rest come from [`Instr::fields`]. A field value that does not fit is truncated, and an
/// `(opcode, encoding)` pair the tables do not list falls back to the encoding's first
/// identifier: both are representation errors by the caller, not encoding failures.
pub fn encode(instr: &Instr) -> Vec<u32> {
    // `Fields` stores values by position in its layout; a `Fields` built for another encoding
    // of the same length would silently write the wrong bits. The brief's infallible signature
    // rules out a typed error, so this invariant is asserted in debug builds only.
    debug_assert!(
        instr.fields.encoding() == instr.encoding,
        "Fields were built for {} but the instruction's encoding is {}",
        instr.fields.encoding().xml_name(),
        instr.encoding.xml_name()
    );
    let spec = instr.encoding.spec();
    debug_assert!(
        instr.fields.literal().is_none()
            || super::literal_marker_condition(spec).is_none()
            || super::literal_marker_present(spec, &instr.fields),
        "{} instruction {} carries a literal without the source marker its encoding requires",
        spec.xml_name,
        instr.opcode.mnemonic()
    );
    let mut words = vec![0u32; usize::from(spec.words)];
    let bits = opcode_bits(instr.encoding, instr.opcode);
    if let Some(identifier) = choose_identifier(spec, bits) {
        for (word, pattern) in words.iter_mut().zip(identifier.iter()) {
            *word = *pattern;
        }
    }
    for (index, field) in super::operand_fields(instr.encoding).enumerate() {
        write_field(&mut words, field, instr.fields.value(index));
    }
    if let (Some(field), Some(bits)) = (spec.field("OP"), bits) {
        write_field(&mut words, field, bits);
    }
    words
}

/// The `OP` value the encoding's own table gives `opcode`, falling back to the instruction's
/// canonical encoding and then to the first entry.
fn opcode_bits(encoding: Encoding, opcode: Opcode) -> Option<u32> {
    if let Some(entry) = encoding
        .opcodes()
        .iter()
        .find(|entry| entry.opcode == opcode)
    {
        return Some(entry.opcode_bits);
    }
    if opcode.info().encoding == encoding {
        return Some(opcode.info().opcode_bits);
    }
    encoding.opcodes().first().map(|entry| entry.opcode_bits)
}

/// The identifier pattern whose `OP` field selects `bits`; identifiers differ only in the
/// opcode bits within one encoding.
fn choose_identifier(spec: &EncodingSpec, bits: Option<u32>) -> Option<&'static [u32]> {
    match (spec.field("OP"), bits) {
        (Some(op), Some(bits)) => spec
            .identifiers
            .iter()
            .copied()
            .find(|identifier| {
                identifier
                    .first()
                    .is_some_and(|word| super::read_field(&[*word], op) == bits)
            })
            .or_else(|| spec.identifiers.first().copied()),
        _ => spec.identifiers.first().copied(),
    }
}
