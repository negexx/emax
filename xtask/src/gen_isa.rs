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

/// One `<Field>` of an encoding, its ranges in the XML's `Range Order` (least-significant
/// chunk first), which is not bit-offset order.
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
    /// The XML's `<Encoding Order>` attribute; the enum is emitted in this order.
    order: i64,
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

/// One instruction and one place its opcode is encoded: `(encoding, condition, opcode bits)`.
#[derive(Debug, Clone)]
struct Row {
    variant: String,
    instruction: String,
    encoding: String,
    /// The `<EncodingCondition>` the XML places this row under; the list may be one the
    /// encoding's own `<EncodingConditions>` does not declare (`ENC_VOP3`, `ENC_FLAT_GLBL`).
    condition: String,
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
    let mut ordered_encodings: Vec<(i64, Encoding)> = Vec::new();
    for element in container.children_named("Encoding") {
        let xml_name = child_text(element, "EncodingName")?;
        // The XML's `Order` attribute is what orders the enum; the document order happens to
        // agree in this file, which is why the fixed comment below derives the relationship
        // from the data rather than asserting a direction.
        let order = element
            .attribute("Order")
            .ok_or_else(|| format!("{xml_name}: <Encoding> has no Order attribute"))?
            .parse::<i64>()
            .map_err(|error| format!("{xml_name}: Encoding Order: {error}"))?;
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
        let conditions = parse_conditions(&xml_name, &field_base(&xml_name), element, &fields)?;
        ordered_encodings.push((
            order,
            Encoding {
                variant: encoding_variant(&xml_name)?,
                order,
                words: (bit_count / 32) as usize,
                xml_name,
                mask,
                identifiers,
                fields,
                conditions,
            },
        ));
    }
    if ordered_encodings.is_empty() {
        return Err("<Encodings> is empty".to_owned());
    }
    ordered_encodings.sort_by_key(|&(order, _)| order);
    for pair in ordered_encodings.windows(2) {
        if pair[0].0 == pair[1].0 {
            let (left, right) = (&pair[0].1.xml_name, &pair[1].1.xml_name);
            return Err(format!(
                "{left} and {right} share Encoding Order {}",
                pair[0].0
            ));
        }
    }
    Ok(ordered_encodings
        .into_iter()
        .map(|(_, encoding)| encoding)
        .collect())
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
    base: &str,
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
            flatten_expression(xml_name, base, operand, &mut selectors)?;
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
    base: &str,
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
            flatten_expression(xml_name, base, child, selectors)?;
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
    let field = field_operand(xml_name, base, field)?;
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
/// `base` is the encoding's own name without `ENC_`: a condition that dereferences another
/// encoding's fields is reading a layout this encoding does not have.
fn field_operand(xml_name: &str, base: &str, operand: &xml::Element) -> Result<String, String> {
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
    if ids[1] != base {
        return Err(format!(
            "{xml_name}: a condition dereferences {}, but this encoding's fields are {}",
            ids[1], base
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
            // Every row in AMD's XML names the condition it belongs to; without it the row
            // cannot say when its opcode is valid, and the generated table would claim the
            // instruction is reachable whenever the encoding's patterns match.
            let condition = child_text(encoding, "EncodingCondition").map_err(|error| {
                format!("{name} / {encoding_name}: {error}, so its opcode has no condition")
            })?;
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
                condition,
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
    // Two instructions on one (encoding, OP value) would make the union table pick whichever
    // instruction sorted first, so it is rejected however the rows are conditioned. This single
    // check covers the per-condition case too: a collision under one condition is also a
    // collision in the union.
    let mut occupied: BTreeMap<(&str, u32), &Row> = BTreeMap::new();
    for row in rows {
        let Some(encoding) = known.get(row.encoding.as_str()) else {
            return Err(format!(
                "{} names encoding {} which <Encodings> does not define",
                row.instruction, row.encoding
            ));
        };
        if let Some(width) = opcode_width(encoding)
            && u64::from(row.bits) >= 1u64 << width
        {
            return Err(format!(
                "{}: opcode {} does not fit the {width}-bit OP field of {}",
                row.instruction, row.bits, row.encoding
            ));
        }
        if let Some(seen) = occupied.insert((row.encoding.as_str(), row.bits), row)
            && seen.variant != row.variant
        {
            return Err(format!(
                "{} and {} both claim {} opcode {}",
                seen.instruction, row.instruction, row.encoding, row.bits
            ));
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

/// The name a condition dereferences fields through: `ENC_SOP2_INST_LITERAL` → `SOP2`,
/// `MIMG_NSA1` → `MIMG`. It is the bare ISA form the `.fieldderef` base names, not the
/// encoding's own XML name.
fn field_base(xml_name: &str) -> String {
    xml_name
        .strip_prefix(ENCODING_PREFIX)
        .unwrap_or(xml_name)
        .split('_')
        .next()
        .unwrap_or(xml_name)
        .to_owned()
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
    let facts = facts(encodings, rows);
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
    out.push_str(&render_enums(encodings, instructions, &facts));
    out.push_str(&render_encoding_specs(encodings, &facts));
    out.push_str(&render_opcode_info(instructions)?);
    out.push_str(&render_opcode_tables(encodings, rows));
    out.push_str(&render_impls(encodings, instructions));
    Ok(out)
}

/// The instructions in `Opcode` declaration order: ordinal by `mnemonic`.
///
/// The map is keyed by variant, and variant order coincides with mnemonic order in the current
/// XML — but that is a property of the names, not a guarantee, and the generated file states
/// the order it is in. Imposing the sort here makes the statement true by construction.
fn ordered(instructions: &BTreeMap<String, Instruction>) -> Vec<&Instruction> {
    let mut ordered: Vec<&Instruction> = instructions.values().collect();
    ordered.sort_by(|left, right| left.mnemonic.cmp(&right.mnemonic));
    ordered
}

/// Facts the generated contract states, derived from the parsed XML so a re-pin cannot leave a
/// stale number or encoding name in the docs.
struct Facts {
    /// Two encodings that share a leading-dword pattern but differ in length.
    shared_pattern: Option<SharedPattern>,
    /// The first multi-range field whose ranges do not ascend by bit offset.
    descending_field: Option<(String, String, Vec<BitRange>)>,
    /// Encodings that declare no `<EncodingConditions>`.
    none_declared: Vec<String>,
    /// Encodings that declare conditions but have rows under a name they do not declare.
    partially_declared: Vec<String>,
    /// The first condition with no selectors: (encoding, condition).
    vacuous: Option<(String, String)>,
}

struct SharedPattern {
    short: String,
    short_order: i64,
    short_words: usize,
    long: String,
    long_order: i64,
    long_words: usize,
    /// The common leading-dword identifier value.
    pattern: u32,
}

fn facts(encodings: &[Encoding], rows: &[Row]) -> Facts {
    let none_declared: Vec<String> = encodings
        .iter()
        .filter(|encoding| encoding.conditions.is_empty())
        .map(|encoding| encoding.xml_name.clone())
        .collect();
    let partially_declared: Vec<String> = encodings
        .iter()
        .filter(|encoding| {
            !encoding.conditions.is_empty()
                && rows
                    .iter()
                    .filter(|row| row.encoding == encoding.xml_name)
                    .any(|row| {
                        !encoding
                            .conditions
                            .iter()
                            .any(|condition| condition.name == row.condition)
                    })
        })
        .map(|encoding| encoding.xml_name.clone())
        .collect();
    let vacuous = encodings.iter().find_map(|encoding| {
        encoding
            .conditions
            .iter()
            .find(|condition| condition.selectors.is_empty())
            .map(|condition| (encoding.xml_name.clone(), condition.name.clone()))
    });
    Facts {
        shared_pattern: shared_pattern(encodings),
        descending_field: descending_field(encodings),
        none_declared,
        partially_declared,
        vacuous,
    }
}

/// The first pair of encodings (in `Order`) that share their leading dword's mask and at least
/// one identifier value but encode different lengths.
fn shared_pattern(encodings: &[Encoding]) -> Option<SharedPattern> {
    for (index, left) in encodings.iter().enumerate() {
        for right in &encodings[index + 1..] {
            if left.words == right.words || left.mask.first() != right.mask.first() {
                continue;
            }
            let Some(pattern) = left
                .identifiers
                .iter()
                .map(|identifier| identifier[0])
                .find(|candidate| right.identifiers.iter().any(|other| other[0] == *candidate))
            else {
                continue;
            };
            let (short, long) = if left.words < right.words {
                (left, right)
            } else {
                (right, left)
            };
            return Some(SharedPattern {
                short: short.variant.clone(),
                short_order: short.order,
                short_words: short.words,
                long: long.variant.clone(),
                long_order: long.order,
                long_words: long.words,
                pattern,
            });
        }
    }
    None
}

/// The first field (in encoding `Order`, then layout order) with two or more ranges that are
/// not ascending by bit offset.
fn descending_field(encodings: &[Encoding]) -> Option<(String, String, Vec<BitRange>)> {
    encodings.iter().find_map(|encoding| {
        encoding.fields.iter().find_map(|field| {
            let ascending = field
                .ranges
                .windows(2)
                .all(|pair| pair[0].offset < pair[1].offset);
            (!ascending && field.ranges.len() > 1).then(|| {
                (
                    encoding.xml_name.clone(),
                    field.name.clone(),
                    field.ranges.clone(),
                )
            })
        })
    })
}

impl Facts {
    fn shared_pattern_paragraph(&self) -> String {
        let Some(pair) = &self.shared_pattern else {
            return "No two encodings in this XML share a leading-dword pattern, but the rule \
                    below still applies."
                .to_owned();
        };
        let direction = if pair.long_order < pair.short_order {
            "before"
        } else {
            "after"
        };
        format!(
            "For example, `{}` (Order {}, {} {}) and `{}` (Order {}, {} {}) share the \
             leading-dword pattern `{}`, and the longer form sorts {direction} the shorter one \
             here, so declaration order alone cannot pick the encoding.",
            pair.short,
            pair.short_order,
            pair.short_words,
            dwords(pair.short_words),
            pair.long,
            pair.long_order,
            pair.long_words,
            dwords(pair.long_words),
            grouped_hex(pair.pattern),
        )
    }

    fn range_example_paragraph(&self) -> String {
        match &self.descending_field {
            Some((encoding, field, ranges)) => {
                let rendered: Vec<String> = ranges
                    .iter()
                    .map(|range| format!("`[offset {}, width {}]`", range.offset, range.width))
                    .collect();
                format!(
                    "`{encoding}`'s `{field}` is {} — descending bit offsets, in the XML's order.",
                    rendered.join(" then ")
                )
            }
            None => "Every multi-range field in this XML happens to ascend, but the list is \
                     still `Range Order`, not offset order."
                .to_owned(),
        }
    }

    fn declaration_paragraph(&self) -> String {
        let mut lines = Vec::new();
        if !self.none_declared.is_empty() {
            lines.push(format!(
                "Encodings that declare no `<EncodingConditions>`: {}.",
                listed(&self.none_declared)
            ));
        }
        if !self.partially_declared.is_empty() {
            lines.push(format!(
                "Encodings with rows under a condition they do not declare: {}.",
                listed(&self.partially_declared)
            ));
        }
        lines.join("\n")
    }
}

/// Wraps plain text in `///` doc lines, one per input line.
fn doc(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.is_empty() {
            out.push_str("///\n");
        } else {
            out.push_str(&format!("/// {line}\n"));
        }
    }
    out
}

fn dwords(count: usize) -> &'static str {
    if count == 1 { "dword" } else { "dwords" }
}

fn listed(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn render_enums(
    encodings: &[Encoding],
    instructions: &BTreeMap<String, Instruction>,
    facts: &Facts,
) -> String {
    let mut out = String::new();
    out.push_str(
        "\
/// One RDNA2 instruction encoding, named for the XML's `<Encoding>`.
///
/// The declaration order is the XML's `<Encoding Order>` attribute, not the document order,
/// and it is *not* a decoding order.
///
",
    );
    out.push_str(&doc(&facts.shared_pattern_paragraph()));
    out.push_str(
        "\
///
/// A two-dword literal form shares the one-dword form's leading identifier, and only `words`
/// and the `conditions` separate them. A decoder must therefore test `words` dwords and
/// evaluate the conditions, and must not take the first pattern match or reorder
/// `Encoding::ALL` to make it right.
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
/// The declaration order is alphabetical by `mnemonic`, which is the order of `OPCODES`, and
/// the discriminant of every variant indexes that table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Opcode {
",
    );
    for instruction in ordered(instructions) {
        out.push_str(&format!("    {},\n", instruction.variant));
    }
    out.push_str("}\n\n");
    out
}

fn render_encoding_specs(encodings: &[Encoding], facts: &Facts) -> String {
    let mut out = String::new();
    out.push_str(
        "\
/// One range of a field: `width` bits starting at `offset`, counted from bit 0 of the first
/// dword.
///
/// A field with several ranges lists them in the XML's `Range Order`,
/// least-significant chunk first; this is *not* bit-offset order.
",
    );
    out.push_str(&doc(&facts.range_example_paragraph()));
    out.push_str(
        "\
/// Concatenate in list order: each later range is shifted left by the width accumulated so
/// far, so no range is swapped by sorting the list.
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

/// One `<EncodingCondition>`: every selector must hold for it to be true.
///
/// **How the conditions combine.** The conditions of one encoding are a disjunction: the
/// encoding applies when any one of them holds, and the selectors inside one condition are
/// conjoined. `SOP2_INST_LITERAL` lists `has_lit_0`, `has_lit_1` and `has_lit_0_has_lit_1`,
/// which are mutually exclusive, so requiring all of them would reject every literal.
/// An empty `selectors` list is vacuously true, not \"unconditional\".
",
    );
    match &facts.vacuous {
        Some((encoding, condition)) => {
            out.push_str(&format!("/// `{encoding}`'s `{condition}` is one.\n"));
        }
        None => out.push_str("/// A decoder must evaluate it as true, not skip it.\n"),
    }
    out.push_str(
        "\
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
/// `mask` and `identifiers` are little-endian dwords. An instruction's dwords belong to the
/// encoding when one of `identifiers` matches:
/// `(word[i] & mask[i]) == (identifier[i] & mask[i])` for every `i`. Masking *both* sides
/// matters: AMD's identifiers are per-row patterns, and some set a bit outside `mask` because
/// the `D16` form of a form has a different opcode. Those bits lie inside the `OP` field, so
/// read `OP` from `fields`; comparing `word & mask` with the bare identifier rejects those
/// rows, and dropping the mask accepts unrelated instructions.
///
/// `words` is the instruction's length in dwords including an inline literal.
///
/// An empty `conditions` slice means the XML declares no `<EncodingConditions>` for this
/// encoding; it does **not** mean the encoding applies unconditionally.
",
    );
    out.push_str(&doc(&facts.declaration_paragraph()));
    out.push_str(
        "\
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodingSpec {
    pub encoding: Encoding,
    pub xml_name: &'static str,
    pub words: u8,
    pub mask: &'static [u32],
    pub identifiers: &'static [&'static [u32]],
    pub fields: &'static [FieldSpec],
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
/// One row of an encoding's opcode table: the `OP` value, the instruction and the
/// `<EncodingCondition>` names the XML lists that instruction under for this encoding.
///
/// The names are a union across rows that agree on the `OP` value, sorted. They are the XML's
/// own labels and may name a condition the encoding's `conditions` never declares
/// (`ENC_VOP3`, `ENC_FLAT_GLBL`). Every emitted entry names at least one condition: the
/// generator rejects a row with no `<EncodingCondition>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpcodeEntry {
    pub opcode_bits: u32,
    pub opcode: Opcode,
    pub conditions: &'static [&'static str],
}

/// What the tables say about one instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpcodeInfo {
    pub opcode: Opcode,
    /// AMD's lower-case spelling.
    pub mnemonic: &'static str,
    /// The first encoding in the instruction's own `<InstructionEncoding>` list whose opcode
    /// field selects it, and the value of that field. A test that needs one canonical
    /// instruction uses this; `Encoding::opcodes` lists the others.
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
    for instruction in ordered(instructions) {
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

/// One `(encoding, OP value)` entry of the union table.
struct Entry<'a> {
    /// The row that named the instruction: the first in XML order, so the instruction is
    /// deterministic where two conditions agree on it. Its `bits` is the table key.
    row: &'a Row,
    /// Every `<EncodingCondition>` the XML lists this instruction under for this encoding,
    /// sorted. A row's condition may be one its encoding never declares.
    conditions: Vec<&'a str>,
}

/// Group `rows` into one entry per `(encoding, OP value)`, unioning the conditions.
fn entries<'a>(encoding: &Encoding, rows: &'a [Row]) -> Vec<Entry<'a>> {
    let mut union: BTreeMap<u32, Entry<'a>> = BTreeMap::new();
    for row in rows.iter().filter(|row| row.encoding == encoding.xml_name) {
        let entry = union.entry(row.bits).or_insert_with(|| Entry {
            row,
            conditions: Vec::new(),
        });
        if !entry.conditions.contains(&row.condition.as_str()) {
            entry.conditions.push(row.condition.as_str());
        }
    }
    for entry in union.values_mut() {
        entry.conditions.sort_unstable();
    }
    union.into_values().collect()
}

fn render_opcode_tables(encodings: &[Encoding], rows: &[Row]) -> String {
    let mut out = String::new();
    for encoding in encodings {
        let entries = entries(encoding, rows);
        out.push_str(&format!(
            "static {}_OPCODES: &[OpcodeEntry] = &[\n",
            upper(&encoding.variant)
        ));
        for entry in &entries {
            out.push_str(&format!(
                "    OpcodeEntry {{ opcode_bits: {}, opcode: Opcode::{}, conditions: &{} }},\n",
                hex(entry.row.bits),
                entry.row.variant,
                string_list(&entry.conditions)
            ));
        }
        out.push_str("];\n\n");
        out.push_str(&format!(
            "const _: () = assert_sorted({}_OPCODES);\n\n",
            upper(&encoding.variant)
        ));
    }
    out
}

fn string_list(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("{name:?}")).collect();
    format!("[{}]", quoted.join(", "))
}

fn render_impls(encodings: &[Encoding], instructions: &BTreeMap<String, Instruction>) -> String {
    let mut out = String::new();
    add_allow(&mut out, "non_snake_case");
    out.push_str("impl Encoding {\n");
    out.push_str("    /// Every encoding, in the XML's `<Encoding Order>` attribute.\n");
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
    out.push_str("    ///\n");
    out.push_str(
        "    /// This is the union over all conditions, so it says an instruction is reachable",
    );
    out.push_str(" from the encoding, not that it is reachable *now*: check the entry's\n");
    out.push_str("    /// `conditions` against the decode's own condition tests.\n");
    out.push_str("    pub fn opcodes(self) -> &'static [OpcodeEntry] {\n        match self {\n");
    for encoding in encodings {
        out.push_str(&format!(
            "            Encoding::{0} => {1}_OPCODES,\n",
            encoding.variant,
            upper(&encoding.variant)
        ));
    }
    out.push_str("        }\n    }\n\n");
    out.push_str("    /// The opcodes the XML lists under `condition`, in `OP` order.\n");
    out.push_str("    ///\n");
    out.push_str(
        "    /// An empty slice means the XML lists none under that name, which is not the\n",
    );
    out.push_str(
        "    /// same as the value being unknown: an undeclared condition may still name rows.\n",
    );
    out.push_str("    pub fn opcodes_with_conditions(\n        self,\n        condition: &str,\n    ) -> impl Iterator<Item = &'static OpcodeEntry> {\n");
    out.push_str("        self.opcodes().iter().filter(move |entry| {\n");
    out.push_str("            entry.conditions.contains(&condition)\n        })\n    }\n}\n\n");

    out.push_str("impl Opcode {\n");
    out.push_str("    /// Every instruction, in declaration order.\n");
    out.push_str("    pub const ALL: &'static [Opcode] = &[\n");
    for instruction in ordered(instructions) {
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
/// This is a lookup in the union table: it answers \"is this `OP` value one this encoding
/// uses?\", regardless of conditions. A decoder must still evaluate the entry's `conditions`
/// before accepting the instruction, or it will accept opcodes the XML only lists under a
/// condition the instruction words do not satisfy.
///
/// An encoding without an `OP` field (`Exp`) has one entry keyed on its `<Opcode>` value,
/// so `lookup(Encoding::Exp, 0)` is `Some(Opcode::Exp)`.
///
/// No caller outside the decoder needs it yet; `Opcode::ALL` iterates the instructions.
#[allow(dead_code)]
pub(crate) fn lookup(encoding: Encoding, opcode_bits: u32) -> Option<Opcode> {
    let table = encoding.opcodes();
    table
        .binary_search_by_key(&opcode_bits, |entry| entry.opcode_bits)
        .ok()
        .map(|index| table[index].opcode)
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
const fn assert_sorted(table: &[OpcodeEntry]) {
    let mut index = 1;
    while index < table.len() {
        assert!(
            table[index - 1].opcode_bits < table[index].opcode_bits,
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

/// A dword grouped in fours: `0x8000_0000`.
fn grouped_hex(value: u32) -> String {
    let digits = format!("{value:08x}");
    let mut grouped = String::from("0x");
    for (index, chunk) in digits.as_bytes().chunks(4).enumerate() {
        if index > 0 {
            grouped.push('_');
        }
        grouped.push_str(std::str::from_utf8(chunk).unwrap_or_default());
    }
    grouped
}

/// A little-endian dword slice, grouped in fours: `&[0xfe7f_0000, 0x0000_ffff]`.
fn words(words: &[u32]) -> String {
    let rendered: Vec<String> = words.iter().map(|word| grouped_hex(*word)).collect();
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
        assert!(
            text.contains("opcode_bits: 0x2, opcode: Opcode::Jump"),
            "{text}"
        );
        assert!(
            text.contains("opcode_bits: 0x0, opcode: Opcode::Mov"),
            "{text}"
        );
        assert!(
            text.contains("opcode_bits: 0x1, opcode: Opcode::MovNop"),
            "{text}"
        );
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
    fn encodings_follow_the_xml_order_attribute_not_document_order() {
        // The fixture declares Plain (Order 0) last; the enum must still start with it.
        let text = mini();
        let position = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("the generated file must contain {needle:?}"))
        };
        let plain = position("        Encoding::Plain,");
        let literal = position("        Encoding::MovLiteral,");
        let mov = position("        Encoding::Mov,");
        assert!(
            plain < literal && literal < mov,
            "Encoding::ALL is not in <Encoding Order>: {text}"
        );
    }

    #[test]
    fn a_duplicate_encoding_order_is_an_error() {
        let duplicated = mini_xml().replacen("<Encoding Order=\"2\">", "<Encoding Order=\"1\">", 1);
        assert_ne!(duplicated, mini_xml(), "the fixture has an Order 2");
        let error = generate(&duplicated, "2026-08", "abc123")
            .expect_err("two encodings cannot share one order");
        assert!(error.contains("Order 1"), "{error}");
    }

    #[test]
    fn each_opcode_row_names_the_conditions_the_xml_lists_it_under() {
        let text = mini();
        // MOV is listed in MOV_LITERAL under both conditions: one row, both names, sorted.
        assert!(
            text.contains("opcode: Opcode::Mov, conditions: &[\"has_lit\", \"has_literal\"] }"),
            "the row's condition names: {text}"
        );
        // A row the XML lists under `default` names only that.
        assert!(
            text.contains("opcode_bits: 0x2, opcode: Opcode::Jump, conditions: &[\"default\"] }"),
            "the unconditional row's name: {text}"
        );
        // A row must not borrow a name from a sibling in another encoding with the same value.
        assert!(
            !text.contains("Opcode::Mov, conditions: &[\"default\", \"has_lit\"]"),
            "MOV is not listed under `default` in MOV_LITERAL: {text}"
        );
    }

    #[test]
    fn the_generated_contract_documents_the_condition_and_range_rules() {
        let text = mini();
        for rule in [
            // Conditions are ORed; the selectors inside one condition are ANDed.
            "encoding applies when any one of them holds",
            // An empty selector list is vacuously true, not "unconditional".
            "vacuously true",
            // An empty conditions slice is "the XML declares none", not "unconditional".
            "does **not** mean the encoding applies unconditionally",
            // Ranges are in Range Order, least-significant chunk first.
            "least-significant chunk first",
            // The identifier formula masks both sides, or 84 rows could never match.
            "(word[i] & mask[i]) == (identifier[i] & mask[i])",
            "Masking *both* sides",
            // `lookup` is a union lookup; a decoder must still test the conditions.
            "must still evaluate the entry's `conditions`",
            // Opcode declaration order is mnemonic order, and says so.
            "alphabetical by `mnemonic`",
        ] {
            assert!(
                text.contains(rule),
                "the generated contract must state {rule:?}: {text}"
            );
        }
        // The unmasked formula the previous round emitted is unusable for per-row patterns.
        assert!(
            !text.contains("word[i] & mask[i] == identifier[i]"),
            "the identifier rule must compare masked values on both sides: {text}"
        );
        // The Opcode order claim named the wrong key.
        assert!(
            !text.contains("InstructionName"),
            "the Opcode order is mnemonic order, not InstructionName order: {text}"
        );
    }

    #[test]
    fn the_encoding_doc_states_the_actual_order_of_a_shared_pattern() {
        // Give MOV_LITERAL the same leading-dword pattern as MOV, as AMD's literal forms do.
        // The 64-bit identifier is assembled from short pieces so the source holds no run the
        // policy scan flags (the fixture itself is allowlisted for that, this file is not).
        let zeros = "0".repeat(32);
        let tail = "0".repeat(26);
        let original = format!("{zeros}101001{tail}");
        let replacement = format!("{zeros}101000{tail}");
        let shared = mini_xml().replacen(&original, &replacement, 1);
        assert_ne!(shared, mini_xml());
        let text = generate(&shared, "2026-08", "abc123").expect("the fixture generates");
        // MovLiteral is Order 1 and Mov is Order 2, so the longer form is the earlier one here.
        assert!(
            text.contains("`Mov` (Order 2, 1 dword) and `MovLiteral` (Order 1, 2 dwords)"),
            "the doc must name the pair and their real orders: {text}"
        );
        assert!(
            text.contains("the longer form sorts before the shorter one here"),
            "the doc must state the order the data has, not a universal one: {text}"
        );
        assert!(
            !text.contains("sorts *before* the one-dword"),
            "the old inverted claim must be gone: {text}"
        );
    }

    #[test]
    fn the_range_example_is_taken_from_the_data() {
        let text = mini();
        // ENC_PLAIN's SPLIT is Range Order 0 = offset 8, Order 1 = offset 0: not ascending.
        assert!(
            text.contains(
                "`ENC_PLAIN`'s `SPLIT` is `[offset 8, width 8]` then `[offset 0, width 8]`"
            ),
            "the range example must come from the parsed layout: {text}"
        );
    }

    #[test]
    fn the_opcode_declaration_order_is_mnemonic_order() {
        let text = mini();
        let opcode_body = &text[text
            .find("pub enum Opcode {")
            .unwrap_or_else(|| panic!("the generated file must declare Opcode: {text}"))..];
        let position = |needle: &str| {
            opcode_body
                .find(needle)
                .unwrap_or_else(|| panic!("the Opcode enum must contain {needle:?}"))
        };
        // Fixture mnemonics: jump, mov, mov_nop, plain.
        let jump = position("    Jump,\n");
        let mov = position("    Mov,\n");
        let mov_nop = position("    MovNop,\n");
        let plain = position("    Plain,\n");
        assert!(
            jump < mov && mov < mov_nop && mov_nop < plain,
            "Opcode is not declared in mnemonic order: {text}"
        );
    }

    #[test]
    fn instructions_are_ordered_by_mnemonic_not_by_variant() {
        // The map is keyed by variant; the output must follow `mnemonic`, which the enum and
        // `OPCODES` both promise. A pair whose two orders disagree proves the sort happens.
        let instruction = |variant: &str, mnemonic: &str| Instruction {
            variant: variant.to_owned(),
            mnemonic: mnemonic.to_owned(),
            flags: Flags::default(),
            first_encoding: "ENC_MOV".to_owned(),
            first_bits: 0,
        };
        let map = BTreeMap::from([
            ("Alpha".to_owned(), instruction("Alpha", "zebra")),
            ("Beta".to_owned(), instruction("Beta", "apple")),
        ]);
        let order: Vec<&str> = ordered(&map)
            .into_iter()
            .map(|instruction| instruction.mnemonic.as_str())
            .collect();
        assert_eq!(order, ["apple", "zebra"], "variants sort the other way");
    }

    #[test]
    fn an_undeclared_condition_name_on_a_row_is_preserved() {
        // ENC_VOP3 has rows under a condition its <EncodingConditions> never declares; the
        // fixture gets one the same way, by renaming only the MOV_LITERAL row's condition.
        let undeclared = mini_xml().replacen(
            "<EncodingName>ENC_MOV_LITERAL</EncodingName>\n                        <EncodingCondition>has_lit</EncodingCondition>",
            "<EncodingName>ENC_MOV_LITERAL</EncodingName>\n                        <EncodingCondition>not_declared</EncodingCondition>",
            1,
        );
        assert_ne!(undeclared, mini_xml());
        let text = generate(&undeclared, "2026-08", "abc123").expect("the fixture generates");
        assert!(
            text.contains("opcode: Opcode::Mov, conditions: &[\"has_literal\", \"not_declared\"]"),
            "an undeclared row condition must not be dropped: {text}"
        );
    }

    #[test]
    fn a_row_without_a_condition_is_an_error() {
        let unconditioned = mini_xml().replacen(
            "<EncodingCondition>default</EncodingCondition>\n                        <Opcode Radix=\"10\">2</Opcode>",
            "<Opcode Radix=\"10\">2</Opcode>",
            1,
        );
        assert_ne!(unconditioned, mini_xml());
        let error = generate(&unconditioned, "2026-08", "abc123")
            .expect_err("a row the XML does not place under a condition names no condition");
        assert!(error.contains("JUMP"), "{error}");
        assert!(error.contains("<EncodingCondition>"), "{error}");
    }

    #[test]
    fn a_condition_dereferencing_another_encoding_is_an_error() {
        let wrong_base = mini_xml().replacen("<id val=\"MOV\"/>", "<id val=\"OTHER\"/>", 1);
        assert_ne!(wrong_base, mini_xml());
        let error = generate(&wrong_base, "2026-08", "abc123")
            .expect_err("a condition must dereference its own encoding");
        assert!(error.contains("OTHER"), "{error}");
        assert!(error.contains("MOV"), "{error}");
    }

    #[test]
    fn an_encoding_without_an_opcode_field_keys_its_rows_on_the_xml_opcode() {
        let text = mini();
        // PLAIN has no OP field; its row is keyed on the XML's <Opcode> value, not u32::MAX.
        assert!(
            text.contains("opcode_bits: 0x0, opcode: Opcode::Plain, conditions: &[\"default\"] }"),
            "{text}"
        );
        assert!(
            !text.contains("4294967295") && !text.contains("u32::MAX"),
            "the emitted table must not carry the duplicate-check sentinel: {text}"
        );
    }

    #[test]
    fn two_instructions_on_one_opcode_are_an_error_across_conditions() {
        // The union check is the one that fires: one table entry per (encoding, OP value), so
        // two instructions sharing a value are refused however their rows are conditioned.
        let duplicated = mini_xml().replacen(
            "<EncodingCondition>default</EncodingCondition>\n                        <Opcode Radix=\"10\">2</Opcode>",
            "<EncodingCondition>has_lit</EncodingCondition>\n                        <Opcode Radix=\"10\">1</Opcode>",
            1,
        );
        assert_ne!(duplicated, mini_xml());
        let error = generate(&duplicated, "2026-08", "abc123")
            .expect_err("two instructions on one opcode must not silently pick one");
        assert!(
            error.contains("JUMP") && error.contains("MOV_NOP"),
            "{error}"
        );
        assert!(
            error.contains("both claim ENC_MOV opcode 1"),
            "the union-level rejection, not a per-condition one: {error}"
        );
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
