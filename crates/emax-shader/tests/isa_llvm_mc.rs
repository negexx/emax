//! Round-trip and LLVM MC encoding tests for the RDNA2 decoder/encoder.

use std::path::{Path, PathBuf};

use emax_shader::error::DecodeError;
use emax_shader::generated::{Encoding, Opcode};
use emax_shader::isa::{Instr, decode_one, decode_program, encode};

#[test]
fn every_xml_opcode_round_trips_through_encode_and_decode() {
    for &opcode in Opcode::ALL {
        let instr = Instr::canonical(opcode);
        let words = encode(&instr);
        let decoded = decode_one(&words, 0).unwrap_or_else(|error| {
            panic!(
                "{} ({}) did not decode: {error}",
                opcode.mnemonic(),
                opcode.info().encoding.xml_name()
            )
        });
        assert_eq!(decoded, instr, "{}", opcode.mnemonic());
    }
}

#[test]
fn unknown_opcodes_are_a_typed_error_with_their_pc() {
    let code = [0u32, 0xffff_ffff, 0xffff_ffff];

    assert_eq!(
        decode_one(&code, 1),
        Err(DecodeError::UnknownOpcode {
            pc: 1,
            word: 0xffff_ffff
        })
    );
}

#[test]
fn a_truncated_literal_is_an_error_not_an_overread() {
    let mut fields = emax_shader::isa::Fields::new(Encoding::Sop1InstLiteral);
    assert!(fields.set("SSRC0", 0xff));
    assert!(fields.set("LITERAL", 0x1234_5678));
    let instr = Instr {
        opcode: Opcode::SMovB32,
        encoding: Encoding::Sop1InstLiteral,
        fields,
        len: 2,
    };

    let words = encode(&instr);
    assert_eq!(words.len(), 2);

    assert_eq!(
        decode_one(&words[..1], 0),
        Err(DecodeError::Truncated { pc: 0 })
    );
}

#[test]
fn decode_program_follows_branches_and_skips_inline_data() {
    let mut branch = Instr::canonical(Opcode::SBranch);
    assert!(branch.fields.set("SIMM16", 2));

    let mut code = encode(&branch);
    code.push(0xffff_ffff);
    code.push(0xffff_ffff);
    code.extend(encode(&Instr::canonical(Opcode::SEndpgm)));

    let program = decode_program(&code).unwrap();
    let pcs: Vec<usize> = program.instrs.keys().copied().collect();

    assert_eq!(pcs, [0, 3]);
    assert_eq!(program.instrs[&0].opcode, Opcode::SBranch);
    assert_eq!(program.instrs[&3].opcode, Opcode::SEndpgm);
}

#[test]
fn decode_program_follows_a_far_jump() {
    let mut getpc = Instr::new(Opcode::SGetpcB64, Encoding::Sop1);
    assert!(getpc.fields.set("SDST", 8));
    let mut add = Instr::new(Opcode::SAddU32, Encoding::Sop2InstLiteral);
    assert!(add.fields.set("SDST", 8));
    assert!(add.fields.set("SSRC0", 8));
    assert!(add.fields.set("SSRC1", 0xff));
    assert!(add.fields.set("LITERAL", 4));
    let mut setpc = Instr::new(Opcode::SSetpcB64, Encoding::Sop1);
    assert!(setpc.fields.set("SSRC0", 8));

    let mut code = encode(&getpc);
    code.extend(encode(&add));
    code.extend(encode(&setpc));
    code.push(0xffff_ffff);
    code.extend(encode(&Instr::canonical(Opcode::SEndpgm)));

    let program = decode_program(&code).unwrap();
    let pcs: Vec<usize> = program.instrs.keys().copied().collect();

    assert_eq!(pcs, [0, 1, 3, 5]);
    assert_eq!(program.instrs[&5].opcode, Opcode::SEndpgm);
}

#[test]
fn llvm_mc_encodings_decode_to_their_mnemonics() {
    let Some(mc) = llvm_mc_dir() else {
        println!(
            "note: the llvm-mc-amdgpu pin is absent under target/sdks; \
             run `cargo xtask fetch-sdks` to exercise the MC encodings"
        );
        return;
    };

    // LLVM spells the encoding variant into the mnemonic (`_e32`, `_e64`, `_sdwa`, `_dpp…`);
    // the XML has one mnemonic per opcode, so the comparison strips LLVM's suffix. Lines whose
    // base mnemonic the RDNA2 XML does not define at all (gfx10-only SMRD stores and atomics,
    // the DS `*_src2_*` forms, removed VALU instructions) cannot be produced by a decoder
    // generated from that XML and are counted separately.
    let known: std::collections::BTreeSet<&'static str> =
        Opcode::ALL.iter().map(|opcode| opcode.mnemonic()).collect();

    let mut parsed = 0usize;
    let mut matched = 0usize;
    let mut absent = std::collections::BTreeMap::new();
    let mut absent_lines = Vec::new();
    let mut failures = Vec::new();

    let mut files: Vec<PathBuf> = std::fs::read_dir(&mc)
        .expect("read the pinned MC directory")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "s"))
        .collect();
    files.sort();

    for path in files {
        let text = std::fs::read_to_string(&path).expect("read a pinned MC file");
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut previous: Option<String> = None;
        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if !(line.starts_with("//") || line.starts_with(';') || line.starts_with('#')) {
                previous = Some(line.to_string());
                continue;
            }
            let Some(rest) = gfx10_check(line) else {
                continue;
            };
            let Some((asm, words)) = parse_check(rest, previous.as_deref()) else {
                continue;
            };
            let Some(asm) = asm else {
                continue;
            };
            let Some(expected) = asm.split_whitespace().next() else {
                continue;
            };
            let expected = without_encoding_suffix(expected);
            if !known.contains(expected) {
                *absent.entry(expected.to_string()).or_insert(0) += 1;
                absent_lines.push(format!("{name}:{}: {expected}", index + 1));
                continue;
            }
            parsed += 1;
            match decode_one(&words, 0) {
                Ok(instr) if instr.opcode.mnemonic() == expected => matched += 1,
                Ok(instr) => failures.push(format!(
                    "{name}:{}: expected `{expected}`, decoded `{}` from {:08x?}",
                    index + 1,
                    instr.opcode.mnemonic(),
                    words
                )),
                Err(error) => failures.push(format!(
                    "{name}:{}: expected `{expected}`, decode failed: {error} from {:08x?}",
                    index + 1,
                    words
                )),
            }
        }
    }

    println!(
        "LLVM MC: parsed {parsed}, matched {matched}, failed {}; {} lines name {} instructions \
         the RDNA2 XML does not define",
        parsed - matched,
        absent.values().sum::<usize>(),
        absent.len()
    );
    for (mnemonic, count) in &absent {
        println!("LLVM MC ABSENT {mnemonic} {count}");
    }
    for line in &absent_lines {
        println!("LLVM MC ABSENT LINE {line}");
    }
    for failure in &failures {
        println!("LLVM MC FAIL {failure}");
    }
    assert!(
        parsed > 0,
        "the pinned MC files contain no GFX10 encoding lines"
    );
    assert!(
        matched * 100 >= parsed * 99,
        "only {matched} of {parsed} pinned MC lines decode to their mnemonic ({:.2}%, need 99%)",
        matched as f64 * 100.0 / parsed as f64
    );
}

/// LLVM's encoding-variant suffix, which the XML does not use.
fn without_encoding_suffix(mnemonic: &str) -> &str {
    for suffix in ["_e64", "_e32", "_sdwa", "_dpp16", "_dpp8", "_dpp"] {
        if let Some(stripped) = mnemonic.strip_suffix(suffix) {
            return stripped;
        }
    }
    mnemonic
}

/// The pinned `llvm-mc-amdgpu-*/mc` directory, if `cargo xtask fetch-sdks` has run.
fn llvm_mc_dir() -> Option<PathBuf> {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("sdks");
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(sdk)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("llvm-mc-amdgpu-"))
        })
        .map(|path| path.join("mc"))
        .filter(|path| path.is_dir())
        .collect();
    candidates.sort();
    candidates.pop()
}

/// The text after `GFX10:` on a check line, without accepting `GFX10-ERR:` or
/// `FIXME-GFX10-…`.
fn gfx10_check(line: &str) -> Option<&str> {
    let body = line
        .strip_prefix("//")
        .or_else(|| line.strip_prefix(';'))?
        .trim();
    body.strip_prefix("GFX10:").map(str::trim)
}

/// The assembly text (or the previous line's, when the check omits it) and the
/// little-endian dwords of one `encoding: [0x..,…]` check.
fn parse_check<'a>(
    rest: &'a str,
    previous: Option<&'a str>,
) -> Option<(Option<&'a str>, Vec<u32>)> {
    let (asm, encoding) = match rest.find("encoding:") {
        Some(at) => {
            let asm = rest[..at].trim().trim_end_matches(';').trim();
            (
                if asm.is_empty() { previous } else { Some(asm) },
                &rest[at..],
            )
        }
        None if rest.starts_with('[') => (previous, rest),
        None => return None,
    };
    let open = encoding.find('[')?;
    let close = open + encoding[open..].find(']')?;
    let bytes: Option<Vec<u8>> = encoding[open + 1..close]
        .split(',')
        .map(|byte| u8::from_str_radix(byte.trim().trim_start_matches("0x"), 16).ok())
        .collect();
    let bytes = bytes?;
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let words = bytes
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect();
    Some((asm, words))
}
