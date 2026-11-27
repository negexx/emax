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
            opcodes
                .windows(2)
                .all(|pair| pair[0].opcode_bits < pair[1].opcode_bits),
            "{}'s table is not sorted by its OP value",
            spec.xml_name
        );
        for entry in opcodes {
            assert!(
                !entry.opcode.mnemonic().is_empty(),
                "{}: an opcode with no mnemonic",
                spec.xml_name
            );
            assert!(
                !entry.conditions.is_empty(),
                "{}: opcode {} names no condition",
                spec.xml_name,
                entry.opcode_bits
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
                .binary_search_by_key(&info.opcode_bits, |entry| entry.opcode_bits)
                .is_ok(),
            "{} is not in {}'s table at {}",
            info.mnemonic,
            info.encoding.xml_name(),
            info.opcode_bits
        );
    }
}

#[test]
fn the_opcode_field_is_never_wider_than_the_row_keys() {
    // An OP field wider than the values the XML lists would still decode, but a value wider
    // than the field would have been rejected by the generator; check the keys fit the field.
    for &encoding in Encoding::ALL {
        let spec = encoding.spec();
        let Some(op) = spec.field("OP") else {
            continue;
        };
        let width: u32 = op.ranges.iter().map(|range| u32::from(range.width)).sum();
        for entry in encoding.opcodes() {
            assert!(
                u64::from(entry.opcode_bits) < 1u64 << width,
                "{}: opcode {} does not fit its {width}-bit OP field",
                spec.xml_name,
                entry.opcode_bits
            );
        }
    }
}

#[test]
fn the_encodings_declare_the_layout_a_decoder_reads() {
    // The multi-range OP field that a reader must not re-sort: ENC_MIMG's is [18,7] then [0,1].
    let mimg = Encoding::Mimg.spec();
    let op = mimg.field("OP").expect("ENC_MIMG defines OP");
    assert_eq!(op.ranges.len(), 2, "ENC_MIMG's OP has two ranges");
    assert_eq!((op.ranges[0].offset, op.ranges[0].width), (18, 7));
    assert_eq!((op.ranges[1].offset, op.ranges[1].width), (0, 1));
    assert!(
        op.ranges[0].offset > op.ranges[1].offset,
        "the list is Range Order, not bit-offset order"
    );

    // SOPP's `default` condition has no selectors and is still a condition.
    let sopp = Encoding::Sopp.spec();
    assert!(!sopp.conditions.is_empty(), "ENC_SOPP declares a condition");
    assert_eq!(sopp.conditions[0].name, "default");
    assert!(sopp.conditions[0].selectors.is_empty());

    // An encoding that declares none must not be read as "unconditional".
    assert!(Encoding::FlatGlbl.spec().conditions.is_empty());
}

#[test]
fn exp_has_no_opcode_field_and_looks_up_its_one_instruction() {
    let exp = Encoding::Exp;
    assert!(exp.spec().field("OP").is_none(), "ENC_EXP has no OP field");
    assert_eq!(exp.opcodes().len(), 1);
    assert_eq!(exp.opcodes()[0].opcode, Opcode::Exp);
    assert_eq!(exp.opcodes()[0].opcode_bits, 0);
    assert_eq!(exp.opcodes()[0].conditions, ["default"]);
}

#[test]
fn opcodes_are_declared_in_mnemonic_order() {
    // The generated doc says the enum is alphabetical by mnemonic; that is load-bearing for
    // `OPCODES[opcode as usize]`, so check it on the real tables.
    let mut previous: Option<&str> = None;
    for &opcode in Opcode::ALL {
        let mnemonic = opcode.mnemonic();
        if let Some(previous) = previous {
            assert!(
                previous < mnemonic,
                "{previous} sorts after {mnemonic} in Opcode declaration order"
            );
        }
        previous = Some(mnemonic);
    }
}

#[test]
fn identifiers_that_carry_op_bits_outside_the_mask_exist() {
    // The emitted rule is `(word & mask) == (identifier & mask)` precisely because AMD's
    // per-row patterns set bits the mask excludes (the D16 forms). If this ever drops to 0,
    // the rule's justification changed and the doc should be revisited.
    let mut outside = 0usize;
    for &encoding in Encoding::ALL {
        let spec = encoding.spec();
        for identifier in spec.identifiers {
            let external = identifier
                .iter()
                .zip(spec.mask)
                .any(|(word, mask)| word & !mask != 0);
            if external {
                assert!(
                    spec.field("OP").is_some(),
                    "{}: an identifier sets bits outside the mask but the encoding has no OP \
                     field to read them from",
                    spec.xml_name
                );
                outside += 1;
            }
        }
    }
    assert_eq!(outside, 84, "identifiers that set a bit outside their mask");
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
