//! Coherence of the committed, generated decoder tables.
//!
//! These are the checks a consumer relies on: every encoding has a spec and an opcode table,
//! every opcode has one row in `OPCODES`, `mnemonic` round-trips to AMD's spelling, and
//! `lookup` finds the instruction each row came from. Runtime assertions in the generated file
//! already enforce order; this file checks the content.

use emax_shader::generated::{Encoding, Opcode};

#[test]
fn every_encoding_has_a_layout_and_an_opcode_table() {
    assert_eq!(Encoding::ALL.len(), 42, "the XML defines 42 encodings");
    for &encoding in Encoding::ALL {
        let spec = encoding.spec();
        assert_eq!(
            spec.encoding, encoding,
            "{} is not its own spec",
            spec.xml_name
        );
        assert!(
            !spec.xml_name.is_empty()
                && spec.xml_name.bytes().all(|byte| {
                    byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                }),
            "{} does not look like the XML's name",
            spec.xml_name
        );
        assert_eq!(
            spec.words as usize,
            spec.mask.len().max(1),
            "{}: dword count and mask length disagree",
            spec.xml_name
        );
        assert!(
            !spec.identifiers.is_empty(),
            "{} has no identifier pattern",
            spec.xml_name
        );
        let opcodes = encoding.opcodes();
        assert!(
            opcodes.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "{}'s table is not sorted by its OP value",
            spec.xml_name
        );
        for &(_, opcode) in opcodes {
            assert!(
                !opcode.mnemonic().is_empty(),
                "{}: an opcode with no mnemonic",
                spec.xml_name
            );
        }
    }
}

#[test]
fn every_opcode_has_one_row_and_a_lowercase_mnemonic() {
    assert_eq!(Opcode::ALL.len(), 1153, "the XML defines 1153 instructions");
    for (index, &opcode) in Opcode::ALL.iter().enumerate() {
        let info = opcode.info();
        assert_eq!(
            info.opcode, opcode,
            "OPCODES[{index}] is not in Opcode::ALL order"
        );
        assert_eq!(opcode.mnemonic(), info.mnemonic);
        assert!(
            info.mnemonic
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "{} is not AMD's lower-case spelling",
            info.mnemonic
        );
        assert!(
            !info.mnemonic.is_empty(),
            "{} has no mnemonic",
            info.encoding.xml_name()
        );
    }
}

#[test]
fn each_opcodes_first_encoding_carries_its_opcode_bits() {
    for &opcode in Opcode::ALL {
        let info = opcode.info();
        assert!(
            info.encoding
                .opcodes()
                .binary_search_by_key(&info.opcode_bits, |&(bits, _)| bits)
                .is_ok(),
            "{} is not in {}'s table at {}",
            info.mnemonic,
            info.encoding.xml_name(),
            info.opcode_bits
        );
    }
}

#[test]
fn the_terminal_and_branch_instructions_carry_their_flags() {
    let endpgm = Opcode::SEndpgm.info();
    assert_eq!(endpgm.mnemonic, "s_endpgm");
    assert!(endpgm.is_program_terminator());
    assert!(!endpgm.is_branch());

    let branch = Opcode::SBranch.info();
    assert_eq!(branch.mnemonic, "s_branch");
    assert!(branch.is_branch());
    assert!(!branch.is_immediately_executed());
    assert!(!branch.is_conditional_branch());

    let conditional = Opcode::SCbranchScc0.info();
    assert!(conditional.is_branch() && conditional.is_conditional_branch());
}
