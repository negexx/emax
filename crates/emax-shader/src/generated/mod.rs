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
            for &(bits, opcode) in encoding.opcodes() {
                assert_eq!(
                    lookup(encoding, bits),
                    Some(opcode),
                    "{} does not find its own opcode {bits} ({})",
                    encoding.xml_name(),
                    opcode.mnemonic()
                );
            }
        }
    }

    #[test]
    fn lookup_rejects_a_value_no_instruction_uses() {
        for &encoding in Encoding::ALL {
            let unused = encoding
                .opcodes()
                .last()
                .map(|&(bits, _)| bits)
                .is_none_or(|bits| bits == u32::MAX);
            if unused {
                continue;
            }
            assert_eq!(lookup(encoding, u32::MAX), None, "{}", encoding.xml_name());
        }
    }
}
