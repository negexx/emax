//! Generated tables. Nothing here is edited by hand: each file names its generator in its
//! header, and `cargo xtask gen-isa --check` fails CI when a committed file drifts from it.

#[rustfmt::skip]
mod isa;

pub use isa::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_finds_every_instruction_in_the_encoding_its_table_lists_it() {
        for &encoding in Encoding::ALL {
            for entry in encoding.opcodes() {
                assert_eq!(
                    lookup(encoding, entry.opcode_bits),
                    Some(entry.opcode),
                    "{} does not find its own opcode {} ({})",
                    encoding.xml_name(),
                    entry.opcode_bits,
                    entry.opcode.mnemonic()
                );
            }
        }
    }

    #[test]
    fn lookup_rejects_a_value_no_instruction_uses() {
        for &encoding in Encoding::ALL {
            let table = encoding.opcodes();
            // Probe the interior of the table, not just `u32::MAX`: a binary search that is
            // wrong between entries still finds the last element.
            let Some(&last) = table.last() else {
                continue;
            };
            let interior =
                (0..last.opcode_bits).find(|candidate| lookup(encoding, *candidate).is_none());
            if let Some(interior) = interior {
                assert_eq!(
                    lookup(encoding, interior),
                    None,
                    "{}: {interior} is not one of its opcodes",
                    encoding.xml_name()
                );
            }
            // An OP field is at most 8 bits in this ISA, so the maximum is always unused.
            assert_eq!(lookup(encoding, u32::MAX), None, "{}", encoding.xml_name());
        }
    }

    #[test]
    fn every_entry_names_at_least_one_condition() {
        for &encoding in Encoding::ALL {
            for entry in encoding.opcodes() {
                assert!(
                    !entry.conditions.is_empty(),
                    "{} opcode {} names no condition",
                    encoding.xml_name(),
                    entry.opcode_bits
                );
            }
        }
    }

    #[test]
    fn opcodes_with_conditions_narrows_the_union() {
        // SOP2_INST_LITERAL: 51 rows under each of three conditions, 51 distinct opcodes.
        let literal = Encoding::Sop2InstLiteral;
        let union: Vec<_> = literal
            .opcodes()
            .iter()
            .map(|entry| entry.opcode_bits)
            .collect();
        for condition in ["has_lit_0", "has_lit_1", "has_lit_0_has_lit_1"] {
            let under: Vec<_> = literal
                .opcodes_with_conditions(condition)
                .map(|entry| entry.opcode_bits)
                .collect();
            assert_eq!(under, union, "SOP2_INST_LITERAL under {condition}");
        }
        assert_eq!(
            literal.opcodes_with_conditions("no_such_condition").count(),
            0
        );
    }

    #[test]
    fn vop2_inst_literal_does_not_admit_opcodes_its_default_condition_excludes() {
        // The union has 47 entries; only 4 are listed under `default`. A decoder that
        // validated `default` and then looked the value up in the union would accept 43 it
        // must reject.
        let literal = Encoding::Vop2InstLiteral;
        assert_eq!(literal.opcodes().len(), 47);
        let default: Vec<&str> = literal
            .opcodes_with_conditions("default")
            .map(|entry| entry.opcode.mnemonic())
            .collect();
        assert_eq!(
            default,
            ["v_fmamk_f32", "v_fmaak_f32", "v_fmamk_f16", "v_fmaak_f16"]
        );
    }
}
