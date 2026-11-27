//! Generates `crates/emax-shader/src/generated/isa.rs` from AMD's machine-readable ISA XML.
//!
//! The XML comes from the pinned `amd-isa` download (`xtask/sdk-pins.txt`), fetched by
//! `cargo xtask fetch-sdks`. The generated file is committed, so `--check` fails a build whose
//! committed decoder no longer matches the generator.
//!
//! Every table is emitted from a `BTreeMap` or from the XML's own element order, so no hash
//! iteration order reaches the output and two runs over one XML are byte-identical.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{sdks, xml};

/// The committed decoder, relative to the repository root.
pub const OUTPUT: &str = "crates/emax-shader/src/generated/isa.rs";
const PIN_NAME: &str = "amd-isa";
const XML_MEMBER: &str = "rdna2.xml";
const OP_FIELD: &str = "OP";
const ENCODING_PREFIX: &str = "ENC_";

/// What `gen-isa` did to the committed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The file was (re)written from the pinned XML.
    Written(PathBuf),
    /// The file already matches the generator's output.
    Unchanged(PathBuf),
    /// `--check`: the committed file differs from the generator's output.
    Stale(PathBuf),
}

/// Reads the pinned XML, generates the decoder and writes it, or with `check` compares the
/// committed file without writing.
pub fn run(root: &Path, check: bool) -> Result<Outcome, Box<dyn Error>> {
    let pins = sdks::load_pins(&root.join("xtask").join("sdk-pins.txt"))?;
    let pin = pins
        .iter()
        .find(|pin| pin.name == PIN_NAME)
        .ok_or_else(|| format!("no `{PIN_NAME}` pin in xtask/sdk-pins.txt"))?;
    let member = pin
        .extract
        .iter()
        .find(|(_, dest)| dest == XML_MEMBER)
        .ok_or_else(|| format!("pin {PIN_NAME} does not extract {XML_MEMBER}"))?;
    let xml_path = root
        .join(sdks::SDKS_DIR)
        .join(format!("{}-{}", pin.name, pin.version))
        .join(&member.1);
    let xml_text = fs::read_to_string(&xml_path).map_err(|error| {
        format!(
            "{}: {error}; run `cargo xtask fetch-sdks` first",
            xml_path.display()
        )
    })?;
    let generated = generate(&xml_text, &pin.version, &pin.sha256)
        .map_err(|reason| format!("{}: {reason}", xml_path.display()))?;
    let output = root.join(OUTPUT);
    if check {
        let matches = fs::read(&output).is_ok_and(|current| current == generated.as_bytes());
        return Ok(if matches {
            Outcome::Unchanged(output)
        } else {
            Outcome::Stale(output)
        });
    }
    let current = fs::read(&output).unwrap_or_default();
    if current == generated.as_bytes() {
        return Ok(Outcome::Unchanged(output));
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    fs::write(&output, generated.as_bytes())
        .map_err(|error| format!("{}: {error}", output.display()))?;
    Ok(Outcome::Written(output))
}

/// One bit range of a field, `offset` from bit 0 of the first dword.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BitRange {
    offset: u8,
    width: u8,
}

/// One `<Field>` of an encoding, its ranges in the XML's `Order` (low to high).
#[derive(Debug, Clone)]
struct Field {
    name: String,
    ranges: Vec<BitRange>,
}

/// One `(field, accepted values, negated)` test from an encoding condition.
#[derive(Debug, Clone)]
struct Selector {
    field: String,
    values: Vec<u32>,
    exclude: bool,
}

/// One `<EncodingCondition>`: all its selectors must hold.
#[derive(Debug, Clone)]
struct Condition {
    name: String,
    selectors: Vec<Selector>,
}

/// One `<Encoding>`: the word patterns that select it, its field layout and its conditions.
#[derive(Debug, Clone)]
struct Encoding {
    xml_name: String,
    variant: String,
    words: usize,
    mask: Vec<u32>,
    identifiers: Vec<Vec<u32>>,
    fields: Vec<Field>,
    conditions: Vec<Condition>,
}

/// The XML's `<InstructionFlags>` as one bit per flag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Flags {
    branch: bool,
    conditional_branch: bool,
    indirect_branch: bool,
    terminator: bool,
    immediately_executed: bool,
}

impl Flags {
    fn expression(self) -> String {
        let mut terms = Vec::new();
        for (set, name) in [
            (self.branch, "FLAG_BRANCH"),
            (self.conditional_branch, "FLAG_CONDITIONAL_BRANCH"),
            (self.indirect_branch, "FLAG_INDIRECT_BRANCH"),
            (self.terminator, "FLAG_TERMINATOR"),
            (self.immediately_executed, "FLAG_IMMEDIATELY_EXECUTED"),
        ] {
            if set {
                terms.push(name);
            }
        }
        if terms.is_empty() {
            "0".to_owned()
        } else {
            terms.join(" | ")
        }
    }
}

const FLAG_BRANCH: u8 = 1;
const FLAG_CONDITIONAL_BRANCH: u8 = 2;
const FLAG_INDIRECT_BRANCH: u8 = 4;
const FLAG_TERMINATOR: u8 = 8;
const FLAG_IMMEDIATELY_EXECUTED: u8 = 16;

/// One instruction and one place its opcode is encoded: `(encoding, opcode bits)`.
#[derive(Debug, Clone)]
struct Row {
    variant: String,
    instruction: String,
    encoding: String,
    bits: u32,
}

/// An instruction with every field the generated API needs, in its first-listed encoding.
#[derive(Debug, Clone)]
struct Instruction {
    variant: String,
    mnemonic: String,
    flags: Flags,
    first_encoding: String,
    first_bits: u32,
}

/// Renders the whole generated file for one ISA XML document.
pub fn generate(xml_text: &str, label: &str, zip_sha256: &str) -> Result<String, String> {
    let root = xml::parse(xml_text)?;
    let isa = root
        .child("ISA")
        .ok_or_else(|| "the document has no <ISA> element".to_owned())?;
    let encodings = parse_encodings(isa)?;
    let (instructions, rows) = parse_instructions(isa)?;
    check_tables(&encodings, &instructions, &rows)?;
    // One table row per distinct (encoding, opcode) pair: an instruction encoded twice in one
    // encoding (SOP2's literal forms) shares one row.
    let entries: usize = rows
        .iter()
        .map(|row| (row.encoding.as_str(), row.bits))
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    render(
        &encodings,
        &instructions,
        &rows,
        &Summary {
            encodings: encodings.len(),
            instructions: instructions.len(),
            entries,
        },
        label,
        zip_sha256,
    )
}

/// The counts the generated header states.
struct Summary {
    encodings: usize,
    instructions: usize,
    entries: usize,
}

fn parse_encodings(isa: &xml::Element) -> Result<Vec<Encoding>, String> {
    let container = isa
        .child("Encodings")
        .ok_or_else(|| "<ISA> has no <Encodings> element".to_owned())?;
    let mut encodings: Vec<Encoding> = Vec::new();
    for element in container.children_named("Encoding") {
        let xml_name = child_text(element, "EncodingName")?;
        let bit_count = child_text(element, "BitCount")?
            .parse::<u32>()
            .map_err(|error| format!("{xml_name}: BitCount: {error}"))?;
        if bit_count == 0 || bit_count % 32 != 0 || bit_count > 160 {
            return Err(format!(
                "{xml_name}: BitCount {bit_count} is not 32, 64, 96, 128 or 160"
            ));
        }
        let mask = parse_bits(
            &xml_name,
            "EncodingIdentifierMask",
            &child_text(element, "EncodingIdentifierMask")?,
            bit_count,
        )?;
        let identifiers = element
            .child("EncodingIdentifiers")
            .map(|list| {
                list.children_named("EncodingIdentifier")
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if identifiers.is_empty() {
            return Err(format!("{xml_name} lists no <EncodingIdentifier>"));
        }
        let identifiers = identifiers
            .iter()
            .map(|identifier| {
                parse_bits(
                    &xml_name,
                    "EncodingIdentifier",
                    identifier.text(),
                    bit_count,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let fields = parse_fields(&xml_name, element)?;
        let conditions = parse_conditions(&xml_name, element, &fields)?;
        encodings.push(Encoding {
            variant: encoding_variant(&xml_name)?,
            words: (bit_count / 32) as usize,
            xml_name,
            mask,
            identifiers,
            fields,
            conditions,
        });
    }
    if encodings.is_empty() {
        return Err("<Encodings> is empty".to_owned());
    }
    Ok(encodings)
}

fn parse_fields(xml_name: &str, encoding: &xml::Element) -> Result<Vec<Field>, String> {
    let Some(bitmap) = encoding
        .child("MicrocodeFormat")
        .and_then(|format| format.child("BitMap"))
    else {
        return Ok(Vec::new());
    };
    let mut fields: Vec<Field> = Vec::new();
    for field in bitmap.children_named("Field") {
        let name = child_text(field, "FieldName")?;
        if fields.iter().any(|seen| seen.name == name) {
            return Err(format!("{xml_name}: field {name} is listed twice"));
        }
        let layout = field
            .child("BitLayout")
            .ok_or_else(|| format!("{xml_name}: field {name} has no <BitLayout>"))?;
        let mut ranges: Vec<(u32, BitRange)> = Vec::new();
        for range in layout.children_named("Range") {
            let order = range.attribute("Order").map_or(Ok(0), |order| {
                order
                    .parse::<u32>()
                    .map_err(|error| format!("{xml_name}: {name}: Range Order: {error}"))
            })?;
            let width = child_text(range, "BitCount")?
                .parse::<u8>()
                .map_err(|error| format!("{xml_name}: {name}: BitCount: {error}"))?;
            let offset = child_text(range, "BitOffset")?
                .parse::<u8>()
                .map_err(|error| format!("{xml_name}: {name}: BitOffset: {error}"))?;
            if width == 0 {
                return Err(format!("{xml_name}: {name}: a zero-width range"));
            }
            ranges.push((order, BitRange { offset, width }));
        }
        if ranges.is_empty() {
            return Err(format!("{xml_name}: {name} has no <Range>"));
        }
        ranges.sort_by_key(|&(order, _)| order);
        for pair in ranges.windows(2) {
            let (low, high) = (&pair[0].1, &pair[1].1);
            if low.offset < high.offset + high.width && high.offset < low.offset + low.width {
                return Err(format!("{xml_name}: {name} has overlapping ranges"));
            }
        }
        fields.push(Field {
            name,
            ranges: ranges.into_iter().map(|(_, range)| range).collect(),
        });
    }
    Ok(fields)
}

fn parse_conditions(
    xml_name: &str,
    encoding: &xml::Element,
    fields: &[Field],
) -> Result<Vec<Condition>, String> {
    let Some(container) = encoding.child("EncodingConditions") else {
        return Ok(Vec::new());
    };
    let own: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
    let mut conditions = Vec::new();
    for condition in container.children_named("EncodingCondition") {
        let name = child_text(condition, "ConditionName")?;
        let expression = condition
            .child("CondtionExpression")
            .ok_or_else(|| format!("{xml_name}: condition {name} has no expression"))?;
        let mut selectors = Vec::new();
        for operand in expression.children_named("op") {
            flatten_expression(xml_name, operand, &mut selectors)?;
        }
        for selector in &selectors {
            if !own.contains(&selector.field.as_str()) {
                return Err(format!(
                    "{xml_name}: condition {name} tests field {} which the encoding's layout does not define",
                    selector.field
                ));
            }
        }
        conditions.push(Condition { name, selectors });
    }
    Ok(conditions)
}

/// Flattens one condition operand into the selectors that must all hold. AMD's RDNA2 XML uses
/// only `&&`, `==`, `!=`, `.within`, `.notwithin` and a bare `1` literal.
fn flatten_expression(
    xml_name: &str,
    expression: &xml::Element,
    selectors: &mut Vec<Selector>,
) -> Result<(), String> {
    if expression.name != "op" {
        return Err(format!(
            "{xml_name}: unexpected <{}> in a condition",
            expression.name
        ));
    }
    let operator = expression
        .attribute("type")
        .ok_or_else(|| format!("{xml_name}: an <op> without a type"))?;
    if operator == "&&" {
        for child in expression.children_named("op") {
            flatten_expression(xml_name, child, selectors)?;
        }
        return Ok(());
    }
    let exclude = match operator {
        "==" | ".within" => false,
        "!=" | ".notwithin" => true,
        other => {
            return Err(format!(
                "{xml_name}: unsupported condition operator {other}"
            ));
        }
    };
    let mut operands = expression.children_named("op");
    let field = operands
        .next()
        .ok_or_else(|| format!("{xml_name}: {operator} without a field"))?;
    let field = field_operand(xml_name, field)?;
    let values: Vec<u32> = expression
        .children
        .iter()
        .filter(|child| child.name == "lit")
        .map(|literal| parse_literal(xml_name, literal))
        .collect::<Result<_, _>>()?;
    let values = if values.is_empty() {
        let array = expression
            .children
            .iter()
            .find(|child| child.attribute("type") == Some(".cons_array"))
            .ok_or_else(|| format!("{xml_name}: {operator} without a value"))?;
        array
            .children_named("lit")
            .map(|literal| parse_literal(xml_name, literal))
            .collect::<Result<_, _>>()?
    } else {
        values
    };
    if values.is_empty() {
        return Err(format!("{xml_name}: {operator} without values"));
    }
    selectors.push(Selector {
        field,
        values,
        exclude,
    });
    Ok(())
}

/// The field named by `<op type=".fieldderef"><op type=".fieldderef">INST BASE</op> FIELD</op>`.
fn field_operand(xml_name: &str, operand: &xml::Element) -> Result<String, String> {
    if operand.attribute("type") != Some(".fieldderef") {
        return Err(format!(
            "{xml_name}: condition operand is not a field reference"
        ));
    }
    let ids: Vec<String> = operand
        .child("op")
        .map(|base| {
            base.children_named("id")
                .filter_map(|id| id.attribute("val").map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if ids.len() != 2 || ids[0] != "INST" {
        return Err(format!(
            "{xml_name}: a field reference must dereference INST, found {ids:?}"
        ));
    }
    operand
        .child("id")
        .and_then(|id| id.attribute("val"))
        .map(str::to_owned)
        .ok_or_else(|| format!("{xml_name}: a field reference without a field name"))
}

fn parse_literal(xml_name: &str, literal: &xml::Element) -> Result<u32, String> {
    let text = literal
        .attribute("val")
        .ok_or_else(|| format!("{xml_name}: a <lit> without a val"))?;
    let radix = literal.attribute("Radix").unwrap_or("10");
    let parsed = match radix {
        "10" => text.parse::<u32>(),
        "16" => u32::from_str_radix(text, 16),
        other => {
            return Err(format!(
                "{xml_name}: unsupported literal radix {other} for {text}"
            ));
        }
    };
    parsed.map_err(|error| format!("{xml_name}: literal {text}: {error}"))
}

fn parse_instructions(
    isa: &xml::Element,
) -> Result<(BTreeMap<String, Instruction>, Vec<Row>), String> {
    let container = isa
        .child("Instructions")
        .ok_or_else(|| "<ISA> has no <Instructions> element".to_owned())?;
    let mut instructions: BTreeMap<String, Instruction> = BTreeMap::new();
    let mut rows = Vec::new();
    for instruction in container.children_named("Instruction") {
        let name = child_text(instruction, "InstructionName")?;
        let variant = variant_name(&name)?;
        let flags = parse_flags(&name, instruction)?;
        let encodings = instruction
            .child("InstructionEncodings")
            .map(|list| {
                list.children_named("InstructionEncoding")
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if encodings.is_empty() {
            return Err(format!("{name} lists no <InstructionEncoding>"));
        }
        for encoding in encodings {
            let encoding_name = child_text(encoding, "EncodingName")?;
            let opcode = encoding
                .child("Opcode")
                .ok_or_else(|| format!("{name} / {encoding_name}: no <Opcode>"))?;
            let radix = opcode.attribute("Radix").unwrap_or("10");
            let bits = match radix {
                "10" => opcode.text().parse::<u32>(),
                "16" => u32::from_str_radix(opcode.text(), 16),
                other => {
                    return Err(format!(
                        "{name} / {encoding_name}: unsupported Opcode radix {other}"
                    ));
                }
            }
            .map_err(|error| format!("{name} / {encoding_name}: Opcode: {error}"))?;
            match instructions.get(&variant) {
                Some(seen) if seen.flags != flags => {
                    return Err(format!("{name}: two rows disagree on its flags"));
                }
                Some(_) => {}
                None => {
                    instructions.insert(
                        variant.clone(),
                        Instruction {
                            variant: variant.clone(),
                            mnemonic: name.to_ascii_lowercase(),
                            flags,
                            first_encoding: encoding_name.clone(),
                            first_bits: bits,
                        },
                    );
                }
            }
            rows.push(Row {
                variant: variant.clone(),
                instruction: name.clone(),
                encoding: encoding_name,
                bits,
            });
        }
    }
    if instructions.is_empty() {
        return Err("<Instructions> is empty".to_owned());
    }
    Ok((instructions, rows))
}

fn parse_flags(name: &str, instruction: &xml::Element) -> Result<Flags, String> {
    let Some(element) = instruction.child("InstructionFlags") else {
        return Ok(Flags::default());
    };
    let flag = |flag: &str| -> Result<bool, String> {
        match element_text(&element.name, element, flag)?.as_str() {
            "TRUE" => Ok(true),
            "FALSE" => Ok(false),
            other => Err(format!("{name}: {flag} is {other}, expected TRUE or FALSE")),
        }
    };
    Ok(Flags {
        branch: flag("IsBranch")?,
        conditional_branch: flag("IsConditionalBranch")?,
        indirect_branch: flag("IsIndirectBranch")?,
        terminator: flag("IsProgramTerminator")?,
        immediately_executed: flag("IsImmediatelyExecuted")?,
    })
}

fn check_tables(
    encodings: &[Encoding],
    instructions: &BTreeMap<String, Instruction>,
    rows: &[Row],
) -> Result<(), String> {
    let known: BTreeMap<&str, &Encoding> = encodings
        .iter()
        .map(|encoding| (encoding.xml_name.as_str(), encoding))
        .collect();
    if known.len() != encodings.len() {
        return Err("two encodings share an XML name".to_owned());
    }
    let mut variants: BTreeMap<&str, &str> = BTreeMap::new();
    for encoding in encodings {
        if let Some(seen) = variants.insert(&encoding.variant, &encoding.xml_name) {
            return Err(format!(
                "{} and {} both become the variant {}",
                seen, encoding.xml_name, encoding.variant
            ));
        }
    }
    let mut mnemonics: BTreeMap<&str, &str> = BTreeMap::new();
    for instruction in instructions.values() {
        if let Some(seen) = mnemonics.insert(&instruction.mnemonic, &instruction.variant) {
            return Err(format!(
                "{seen} and {} share the mnemonic {}",
                instruction.variant, instruction.mnemonic
            ));
        }
    }
    let mut occupied: BTreeMap<(&str, u32), &Row> = BTreeMap::new();
    for row in rows {
        let Some(encoding) = known.get(row.encoding.as_str()) else {
            return Err(format!(
                "{} names encoding {} which <Encodings> does not define",
                row.instruction, row.encoding
            ));
        };
        let key = match opcode_width(encoding) {
            Some(width) => {
                if u64::from(row.bits) >= 1u64 << width {
                    return Err(format!(
                        "{}: opcode {} does not fit the {width}-bit OP field of {}",
                        row.instruction, row.bits, row.encoding
                    ));
                }
                (row.encoding.as_str(), row.bits)
            }
            // Without an OP field the identifier pattern alone names the instruction.
            None => (row.encoding.as_str(), u32::MAX),
        };
        if let Some(seen) = occupied.insert(key, row) {
            if seen.variant != row.variant {
                return Err(format!(
                    "{} and {} both claim {} opcode {}",
                    seen.instruction, row.instruction, row.encoding, row.bits
                ));
            }
        }
    }
    Ok(())
}

fn opcode_width(encoding: &Encoding) -> Option<u32> {
    let field = encoding
        .fields
        .iter()
        .find(|field| field.name == OP_FIELD)?;
    Some(
        field
            .ranges
            .iter()
            .map(|range| u32::from(range.width))
            .sum(),
    )
}

/// Parses a binary `0`/`1` string (most significant bit first) into little-endian dwords.
fn parse_bits(encoding: &str, what: &str, bits: &str, bit_count: u32) -> Result<Vec<u32>, String> {
    let bits = bits.trim();
    if bits.len() as u32 != bit_count {
        return Err(format!(
            "{encoding}: {what} has {} bits, expected {bit_count}",
            bits.len()
        ));
    }
    let mut words = vec![0u32; (bit_count / 32) as usize];
    for (index, bit) in bits.bytes().rev().enumerate() {
        let value = match bit {
            b'0' => 0,
            b'1' => 1,
            other => {
                return Err(format!(
                    "{encoding}: {what} has the byte {other}, not a 0 or a 1"
                ));
            }
        };
        words[index / 32] |= value << (index % 32);
    }
    Ok(words)
}

/// `V_CMPX_EQ_F64` → `VCmpxEqF64`: each underscore-separated part capitalised and lowercased.
fn variant_name(xml_name: &str) -> Result<String, String> {
    let parts: Vec<&str> = xml_name.split('_').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    {
        return Err(format!(
            "{xml_name}: names must be upper-case letters, digits and single underscores"
        ));
    }
    Ok(parts
        .iter()
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let rest = chars.as_str().to_ascii_lowercase();
                    format!("{}{rest}", first.to_ascii_uppercase())
                }
                None => String::new(),
            }
        })
        .collect())
}

fn encoding_variant(xml_name: &str) -> Result<String, String> {
    variant_name(xml_name.strip_prefix(ENCODING_PREFIX).unwrap_or(xml_name))
}

fn child_text(element: &xml::Element, name: &str) -> Result<String, String> {
    element_text(&element.name, element, name)
}

fn element_text(parent: &str, element: &xml::Element, name: &str) -> Result<String, String> {
    element
        .child(name)
        .map(|child| child.text().to_owned())
        .ok_or_else(|| format!("<{parent}> has no <{name}>"))
}

fn render(
    encodings: &[Encoding],
    instructions: &BTreeMap<String, Instruction>,
    rows: &[Row],
    summary: &Summary,
    label: &str,
    zip_sha256: &str,
) -> Result<String, String> {
    let mut out = String::new();
    out.push_str(&format!(
        "\
//! RDNA2 opcode and field tables, generated from AMD's machine-readable ISA XML.
//!
//! Generated by `cargo xtask gen-isa`; never edit this file by hand. Change the generator
//! (`xtask/src/gen_isa.rs`) and regenerate.
//!
//! * XML version label: `{label}`
//! * Source archive SHA-256: `{zip_sha256}`
//! * Encodings: {}
//! * Instructions: {}
//! * Opcode table entries: {} (one per distinct (encoding, OP value) pair)

",
        summary.encodings, summary.instructions, summary.entries
    ));
    out.push_str(&format!(
        "\
/// The instruction is a branch.
pub const FLAG_BRANCH: u8 = {FLAG_BRANCH};
/// The branch is conditional on a status register or the debug system.
pub const FLAG_CONDITIONAL_BRANCH: u8 = {FLAG_CONDITIONAL_BRANCH};
/// The branch target comes from a register, not from an immediate.
pub const FLAG_INDIRECT_BRANCH: u8 = {FLAG_INDIRECT_BRANCH};
/// The instruction ends the program.
pub const FLAG_TERMINATOR: u8 = {FLAG_TERMINATOR};
/// The instruction is executed before all preceding instructions have completed.
pub const FLAG_IMMEDIATELY_EXECUTED: u8 = {FLAG_IMMEDIATELY_EXECUTED};

"
    ));
    out.push_str(&render_enums(encodings, instructions));
    out.push_str(&render_encoding_specs(encodings));
    out.push_str(&render_opcode_info(instructions)?);
    out.push_str(&render_opcode_tables(encodings, rows));
    out.push_str(&render_impls(encodings, instructions));
    Ok(out)
}

fn render_enums(encodings: &[Encoding], instructions: &BTreeMap<String, Instruction>) -> String {
    let mut out = String::new();
    out.push_str(
        "\
/// One RDNA2 instruction encoding, named for the XML's `<Encoding>`.
///
/// The declaration order is the XML's `<Encoding Order>`. It is *not* a decoding order: a
/// two-dword form such as `Sop2InstLiteral` has the same leading-dword identifier as the
/// one-dword `Sop2`, and only its `conditions` and `words` distinguish it, so a decoder has to
/// test `words` dwords and evaluate the conditions rather than take the first pattern match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Encoding {
",
    );
    for encoding in encodings {
        out.push_str(&format!("    {},\n", encoding.variant));
    }
    out.push_str(
        "\
}

/// One RDNA2 instruction, AMD's mnemonic in `UpperCamel` (`V_CMPX_EQ_F64` is
/// `VCmpxEqF64`); `mnemonic` gives AMD's own lower-case spelling back.
///
/// The declaration order is alphabetical by mnemonic, the order of `OPCODES`, and the
/// discriminant of every variant indexes that table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Opcode {
",
    );
    for instruction in instructions.values() {
        out.push_str(&format!("    {},\n", instruction.variant));
    }
    out.push_str("}\n\n");
    out
}

fn render_encoding_specs(encodings: &[Encoding]) -> String {
    let mut out = String::new();
    out.push_str(
        "\
/// One range of a field: `width` bits starting at `offset`, counted from bit 0 of the first
/// dword. A field's ranges are listed low to high, and its value is their concatenation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitRange {
    pub offset: u8,
    pub width: u8,
}

/// One named operand field of an encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    pub name: &'static str,
    pub ranges: &'static [BitRange],
}

/// One `<EncodingCondition>`: every selector must hold for the encoding to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Condition {
    pub name: &'static str,
    pub selectors: &'static [Selector],
}

/// One test from an encoding condition: a field's value is (or is not) in `values`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selector {
    pub field: &'static str,
    pub values: &'static [u32],
    /// `!=` and `.notwithin` in the XML: hold when the field's value is *not* in `values`.
    pub exclude: bool,
}

/// Everything the XML says about one encoding.
///
/// `mask` and `identifiers` are little-endian dwords; an instruction belongs to the encoding
/// when `word[i] & mask[i] == identifier[i]` for every `i` and one of the identifiers.
/// `words` is the instruction's length in dwords including an inline literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodingSpec {
    pub encoding: Encoding,
    pub xml_name: &'static str,
    pub words: u8,
    pub mask: &'static [u32],
    pub identifiers: &'static [&'static [u32]],
    pub fields: &'static [FieldSpec],
    /// Empty when the encoding is unconditional.
    pub conditions: &'static [Condition],
}

impl EncodingSpec {
    /// The field named `name`, if the layout defines it.
    pub fn field(&self, name: &str) -> Option<&'static FieldSpec> {
        self.fields.iter().find(|field| field.name == name)
    }
}

",
    );
    for encoding in encodings {
        out.push_str(&format!(
            "static {}_SPEC: EncodingSpec = EncodingSpec {{\n",
            upper(&encoding.variant)
        ));
        out.push_str(&format!("    encoding: Encoding::{},\n", encoding.variant));
        out.push_str(&format!("    xml_name: {:?},\n", encoding.xml_name));
        out.push_str(&format!("    words: {},\n", encoding.words));
        out.push_str(&format!("    mask: &{},\n", words(&encoding.mask)));
        out.push_str("    identifiers: &[\n");
        for identifier in &encoding.identifiers {
            out.push_str(&format!("        &{},\n", words(identifier)));
        }
        out.push_str("    ],\n");
        out.push_str("    fields: &[\n");
        for field in &encoding.fields {
            let ranges: Vec<String> = field
                .ranges
                .iter()
                .map(|range| {
                    format!(
                        "BitRange {{ offset: {}, width: {} }}",
                        range.offset, range.width
                    )
                })
                .collect();
            out.push_str(&format!(
                "        FieldSpec {{ name: {:?}, ranges: &[{}] }},\n",
                field.name,
                ranges.join(", ")
            ));
        }
        out.push_str("    ],\n");
        if encoding.conditions.is_empty() {
            out.push_str("    conditions: &[],\n");
        } else {
            out.push_str("    conditions: &[\n");
            for condition in &encoding.conditions {
                if condition.selectors.is_empty() {
                    out.push_str(&format!(
                        "        Condition {{ name: {:?}, selectors: &[] }},\n",
                        condition.name
                    ));
                    continue;
                }
                out.push_str(&format!(
                    "        Condition {{ name: {:?}, selectors: &[\n",
                    condition.name
                ));
                for selector in &condition.selectors {
                    out.push_str(&format!(
                        "            Selector {{ field: {:?}, values: &{}, exclude: {} }},\n",
                        selector.field,
                        values(&selector.values),
                        selector.exclude
                    ));
                }
                out.push_str("        ] },\n");
            }
            out.push_str("    ],\n");
        }
        out.push_str("};\n\n");
    }
    out
}

fn render_opcode_info(instructions: &BTreeMap<String, Instruction>) -> Result<String, String> {
    let mut out = String::new();
    out.push_str(
        "\
/// What the tables say about one instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpcodeInfo {
    pub opcode: Opcode,
    /// AMD's lower-case spelling.
    pub mnemonic: &'static str,
    /// The first encoding in document order whose opcode field selects this instruction,
    /// and the value of that field. A test that needs one canonical instruction uses this;
    /// `Encoding::opcodes` lists the others.
    pub encoding: Encoding,
    pub opcode_bits: u32,
    /// The XML's arm of `FLAG_*` bits.
    pub flags: u8,
}

impl OpcodeInfo {
    pub fn is_branch(&self) -> bool {
        self.flags & FLAG_BRANCH != 0
    }

    pub fn is_conditional_branch(&self) -> bool {
        self.flags & FLAG_CONDITIONAL_BRANCH != 0
    }

    pub fn is_indirect_branch(&self) -> bool {
        self.flags & FLAG_INDIRECT_BRANCH != 0
    }

    pub fn is_program_terminator(&self) -> bool {
        self.flags & FLAG_TERMINATOR != 0
    }

    pub fn is_immediately_executed(&self) -> bool {
        self.flags & FLAG_IMMEDIATELY_EXECUTED != 0
    }
}

/// One row per `Opcode`, in `Opcode` declaration order and indexed by its discriminant.
pub static OPCODES: &[OpcodeInfo] = &[
",
    );
    for instruction in instructions.values() {
        out.push_str(&format!(
            "    OpcodeInfo {{ opcode: Opcode::{}, mnemonic: {:?}, encoding: Encoding::{}, opcode_bits: {}, flags: {} }},\n",
            instruction.variant,
            instruction.mnemonic,
            encoding_variant(&instruction.first_encoding)?,
            hex(instruction.first_bits),
            instruction.flags.expression(),
        ));
    }
    out.push_str("];\n\n");
    Ok(out)
}

fn render_opcode_tables(encodings: &[Encoding], rows: &[Row]) -> String {
    let mut out = String::new();
    for encoding in encodings {
        let mut table: BTreeMap<u32, &Row> = BTreeMap::new();
        for row in rows.iter().filter(|row| row.encoding == encoding.xml_name) {
            table.entry(row.bits).or_insert(row);
        }
        out.push_str(&format!(
            "static {}_OPCODES: &[(u32, Opcode)] = &[\n",
            upper(&encoding.variant)
        ));
        for (bits, row) in table {
            out.push_str(&format!("    ({}, Opcode::{}),\n", hex(bits), row.variant));
        }
        out.push_str("];\n\n");
        out.push_str(&format!(
            "const _: () = assert_sorted({}_OPCODES);\n\n",
            upper(&encoding.variant)
        ));
    }
    out
}

fn render_impls(encodings: &[Encoding], instructions: &BTreeMap<String, Instruction>) -> String {
    let mut out = String::new();
    add_allow(&mut out, "non_snake_case");
    out.push_str("impl Encoding {\n");
    out.push_str("    /// Every encoding, in the XML's `<Encoding Order>`.\n");
    out.push_str("    pub const ALL: &'static [Encoding] = &[\n");
    for encoding in encodings {
        out.push_str(&format!("        Encoding::{},\n", encoding.variant));
    }
    out.push_str("    ];\n\n");
    out.push_str("    /// The XML's own name, `ENC_SOP1`.\n");
    out.push_str(
        "    pub fn xml_name(self) -> &'static str {\n        self.spec().xml_name\n    }\n\n",
    );
    out.push_str("    /// The identifier patterns and field layout the XML gives this encoding.\n");
    out.push_str("    pub fn spec(self) -> &'static EncodingSpec {\n        match self {\n");
    for encoding in encodings {
        out.push_str(&format!(
            "            Encoding::{0} => &{1}_SPEC,\n",
            encoding.variant,
            upper(&encoding.variant)
        ));
    }
    out.push_str("        }\n    }\n\n");
    out.push_str("    /// The instruction length in dwords, including an inline literal.\n");
    out.push_str("    pub fn words(self) -> u8 {\n        self.spec().words\n    }\n\n");
    out.push_str("    /// Every opcode the encoding selects, sorted by its `OP` field value.\n");
    out.push_str("    pub fn opcodes(self) -> &'static [(u32, Opcode)] {\n        match self {\n");
    for encoding in encodings {
        out.push_str(&format!(
            "            Encoding::{0} => {1}_OPCODES,\n",
            encoding.variant,
            upper(&encoding.variant)
        ));
    }
    out.push_str("        }\n    }\n}\n\n");

    out.push_str("impl Opcode {\n");
    out.push_str("    /// Every instruction, in declaration order.\n");
    out.push_str("    pub const ALL: &'static [Opcode] = &[\n");
    for instruction in instructions.values() {
        out.push_str(&format!("        Opcode::{},\n", instruction.variant));
    }
    out.push_str("    ];\n\n");
    out.push_str("    /// What the tables say about this instruction.\n");
    out.push_str("    pub fn info(self) -> &'static OpcodeInfo {\n        &OPCODES[self as usize]\n    }\n\n");
    add_allow(&mut out, "dead_code");
    out.push_str("    /// AMD's own lower-case spelling.\n");
    out.push_str(
        "    pub fn mnemonic(self) -> &'static str {\n        self.info().mnemonic\n    }\n}\n\n",
    );
    out.push_str(
        "\
/// The instruction `encoding` selects with `opcode_bits` in its `OP` field, if any.
///
/// No caller outside the decoder needs it yet; `Opcode::ALL` iterates the instructions.
#[allow(dead_code)]
pub(crate) fn lookup(encoding: Encoding, opcode_bits: u32) -> Option<Opcode> {
    let table = encoding.opcodes();
    table
        .binary_search_by_key(&opcode_bits, |&(bits, _)| bits)
        .ok()
        .map(|index| table[index].1)
}

/// One row per `Opcode`, in `Opcode` declaration order: a user that reads
/// `OPCODES[opcode as usize]` relies on the two orders agreeing.
const fn assert_indexed() {
    assert!(OPCODES.len() == Opcode::ALL.len(), \"OPCODES and Opcode::ALL differ in length\");
    let mut index = 0;
    while index < OPCODES.len() {
        assert!(
            OPCODES[index].opcode as usize == Opcode::ALL[index] as usize,
            \"OPCODES is not in Opcode declaration order\"
        );
        index += 1;
    }
}

const _: () = assert_indexed();

/// `lookup` binary-searches these tables, so an unsorted one must not compile.
const fn assert_sorted(table: &[(u32, Opcode)]) {
    let mut index = 1;
    while index < table.len() {
        assert!(
            table[index - 1].0 < table[index].0,
            \"an opcode table is not sorted by its OP value\"
        );
        index += 1;
    }
}
",
    );
    out
}

/// `#[allow(...)]` at item level, so the generated file needs no crate-level allow.
fn add_allow(out: &mut String, lint: &str) {
    out.push_str(&format!("#[allow({lint})]\n"));
}

fn upper(variant: &str) -> String {
    variant.to_ascii_uppercase()
}

/// A little-endian dword slice, grouped in fours: `&[0xfe7f_0000, 0x0000_ffff]`.
fn words(words: &[u32]) -> String {
    let rendered: Vec<String> = words
        .iter()
        .map(|word| {
            let digits = format!("{word:08x}");
            let mut grouped = String::from("0x");
            for (index, chunk) in digits.as_bytes().chunks(4).enumerate() {
                if index > 0 {
                    grouped.push('_');
                }
                grouped.push_str(std::str::from_utf8(chunk).unwrap_or_default());
            }
            grouped
        })
        .collect();
    format!("[{}]", rendered.join(", "))
}

fn values(values: &[u32]) -> String {
    let rendered: Vec<String> = values.iter().map(|value| hex(*value)).collect();
    format!("[{}]", rendered.join(", "))
}

fn hex(value: u32) -> String {
    format!("{value:#x}")
}

/// Builds a repository root with the `amd-isa` pin and its extracted XML, for tests.
#[cfg(test)]
pub(crate) fn fixture_root(root: &Path) {
    let pins = format!(
        "{PIN_NAME}\t2026-08\thttps://example.com/isa.zip\t{}\tamdgpu_isa_rdna2.xml=>{XML_MEMBER}\n",
        "0123456789abcdef".repeat(4)
    );
    fs::create_dir_all(root.join("xtask")).expect("create xtask directory");
    fs::write(root.join("xtask").join("sdk-pins.txt"), pins).expect("write pins");
    let sdk = root
        .join(sdks::SDKS_DIR)
        .join(format!("{PIN_NAME}-2026-08"));
    fs::create_dir_all(&sdk).expect("create SDK directory");
    fs::write(
        sdk.join(XML_MEMBER),
        include_str!("../tests-data/isa-mini.xml"),
    )
    .expect("write the fixture XML");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    fn mini_xml() -> &'static str {
        include_str!("../tests-data/isa-mini.xml")
    }

    fn mini() -> String {
        generate(mini_xml(), "2026-08", "abc123").expect("the fixture generates")
    }

    #[test]
    fn generation_is_deterministic() {
        let first = mini();
        assert_eq!(first, mini(), "two runs over one XML are byte-identical");

        for expected in [
            "xtask gen-isa",
            "2026-08",
            "abc123",
            "pub enum Encoding",
            "Encoding::Mov,",
            "Mov,",
            "MovNop,",
            "Jump,",
            "Plain,",
            "MovNop,",
            "Jump,",
            "Plain,",
            "\"mov\"",
            "\"jump\"",
            "pub(crate) fn lookup",
        ] {
            assert!(
                first.contains(expected),
                "generated file must contain {expected:?}"
            );
        }
        assert!(first.ends_with('\n'), "the file ends with a newline");
    }

    #[test]
    fn the_generated_tables_follow_the_xml() {
        let text = mini();

        // ENC_MOV: bits 31..26 = 101000, OP = bit 25 + bits 22..16, bits 24..23 unused.
        assert!(text.contains("0xfe7f_0000"), "the identifier mask: {text}");
        assert!(text.contains("0xa000_0000"), "opcode 0 identifier");
        assert!(text.contains("0xa001_0000"), "opcode 1 identifier");
        assert!(text.contains("0xa002_0000"), "opcode 2 identifier");
        // ENC_MOV_LITERAL is two dwords: its own pattern in dword 0, the literal in dword 1.
        assert!(
            text.contains("mask: &[0xfe7f_0000, 0x0000_0000]"),
            "the 64-bit mask, low dword first: {text}"
        );
        assert!(
            text.contains("&[0xa400_0000, 0x0000_0000]"),
            "the literal encoding's identifier"
        );
        assert!(text.contains("words: 2"), "a 64-bit encoding is two dwords");
        // The OP field is split over two ranges, low range first.
        assert!(text.contains("offset: 16"), "the low opcode range");
        assert!(text.contains("offset: 25"), "the high opcode range");
        // The opcode tables carry each instruction's number.
        assert!(text.contains("(0x2, Opcode::Jump)"), "{text}");
        assert!(text.contains("(0x0, Opcode::Mov)"), "{text}");
        assert!(text.contains("(0x1, Opcode::MovNop)"), "{text}");
        // Branch and terminator flags reach `OPCODES`.
        assert!(
            text.contains("flags: FLAG_BRANCH }"),
            "Jump is a branch: {text}"
        );
        assert!(
            text.contains("flags: FLAG_TERMINATOR | FLAG_IMMEDIATELY_EXECUTED }"),
            "Plain terminates the program: {text}"
        );
        // The XML's conditions become selectors.
        assert!(text.contains("name: \"has_lit\""), "{text}");
    }

    #[test]
    fn check_mode_fails_on_a_stale_file() {
        let dir = TempDir::new("gen-isa-stale");
        fixture_root(&dir);
        let outcome = run(&dir, false).expect("the fixture generates");
        assert!(matches!(outcome, Outcome::Written(_)), "{outcome:?}");
        let written = fs::read_to_string(dir.join(OUTPUT)).expect("read the generated file");

        assert_eq!(
            run(&dir, true).expect("check a current file"),
            Outcome::Unchanged(dir.join(OUTPUT)),
            "the file just written is current"
        );

        fs::write(dir.join(OUTPUT), format!("{written}// stale\n")).expect("edit the file");
        assert_eq!(
            run(&dir, true).expect("check a stale file"),
            Outcome::Stale(dir.join(OUTPUT))
        );
        assert_eq!(
            fs::read_to_string(dir.join(OUTPUT)).expect("read the edited file"),
            format!("{written}// stale\n"),
            "check mode never rewrites the file"
        );

        assert_eq!(
            run(&dir, false).expect("regenerate"),
            Outcome::Written(dir.join(OUTPUT))
        );
        assert_eq!(
            fs::read_to_string(dir.join(OUTPUT)).expect("read the rewritten file"),
            written
        );
        assert_eq!(
            run(&dir, false).expect("a second run changes nothing"),
            Outcome::Unchanged(dir.join(OUTPUT))
        );
    }

    #[test]
    fn a_missing_committed_file_is_stale() {
        let dir = TempDir::new("gen-isa-missing");
        fixture_root(&dir);
        assert_eq!(
            run(&dir, true).expect("check a missing file"),
            Outcome::Stale(dir.join(OUTPUT))
        );
        assert!(
            !dir.join(OUTPUT).exists(),
            "check mode does not create the file"
        );
    }

    #[test]
    fn a_missing_pin_or_xml_names_what_to_run() {
        let dir = TempDir::new("gen-isa-no-pin");
        fs::create_dir_all(dir.join("xtask")).expect("create xtask");
        fs::write(dir.join("xtask").join("sdk-pins.txt"), "# nothing pinned\n")
            .expect("write pins");
        let error = run(&dir, false)
            .expect_err("no pin is an error")
            .to_string();
        assert!(error.contains(PIN_NAME), "{error}");

        let dir = TempDir::new("gen-isa-no-xml");
        fixture_root(&dir);
        fs::remove_file(
            dir.join(sdks::SDKS_DIR)
                .join(format!("{PIN_NAME}-2026-08"))
                .join(XML_MEMBER),
        )
        .expect("remove the XML");
        let error = run(&dir, false)
            .expect_err("no XML is an error")
            .to_string();
        assert!(error.contains("fetch-sdks"), "{error}");
    }

    #[test]
    fn a_duplicate_opcode_for_one_encoding_is_an_error() {
        let duplicated = mini_xml().replacen(
            "<Opcode Radix=\"10\">1</Opcode>",
            "<Opcode Radix=\"10\">0</Opcode>",
            1,
        );
        assert_ne!(duplicated, mini_xml(), "the fixture has an opcode 1");
        let error = generate(&duplicated, "2026-08", "abc123")
            .expect_err("two instructions on one opcode must not silently pick one");
        assert!(error.contains("MOV_NOP"), "{error}");
        assert!(error.contains("MOV"), "{error}");
    }

    #[test]
    fn an_opcode_too_wide_for_its_field_is_an_error() {
        let too_wide = mini_xml().replacen(
            "<Opcode Radix=\"10\">1</Opcode>",
            "<Opcode Radix=\"10\">300</Opcode>",
            1,
        );
        let error =
            generate(&too_wide, "2026-08", "abc123").expect_err("a 9-bit value cannot fit 8 bits");
        assert!(error.contains("MOV_NOP"), "{error}");
        assert!(error.contains("8-bit"), "{error}");
    }
}
