//! A minimal XML reader for AMD's machine-readable ISA files: elements, attributes, text and
//! the five predefined entities (`&lt; &gt; &amp; &quot; &apos;`). No DTD, no namespaces,
//! no CDATA; malformed input is an error naming the line.

use std::fmt;

/// One XML element: its name, attributes, child elements and decoded text content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Element>,
    pub text: String,
}

impl Element {
    /// The value of the attribute named `name`, if present.
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The first child element named `name`.
    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.name == name)
    }

    /// Every child element named `name`, in document order.
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// The element's text content, trimmed.
    pub fn text(&self) -> &str {
        self.text.trim()
    }
}

/// Parses one XML document and returns its root element.
pub fn parse(text: &str) -> Result<Element, String> {
    let mut parser = Parser {
        text: text.trim_start_matches('\u{feff}'),
        pos: 0,
        line: 1,
    };
    parser.skip_misc()?;
    let root = parser.parse_element()?;
    parser.skip_misc()?;
    if !parser.at_end() {
        return Err(parser.error("unexpected content after the root element"));
    }
    Ok(root)
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> Parser<'a> {
    fn error(&self, message: impl fmt::Display) -> String {
        format!("line {}: {message}", self.line)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.text.len()
    }

    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }

    fn starts_with(&self, literal: &str) -> bool {
        self.rest().starts_with(literal)
    }

    /// Advances `bytes` bytes, counting the newlines crossed.
    fn bump(&mut self, bytes: usize) {
        for &byte in &self.text.as_bytes()[self.pos..self.pos + bytes] {
            if byte == b'\n' {
                self.line += 1;
            }
        }
        self.pos += bytes;
    }

    fn expect(&mut self, literal: &str) -> Result<(), String> {
        if self.starts_with(literal) {
            self.bump(literal.len());
            Ok(())
        } else {
            Err(self.error(format!("expected {literal:?}")))
        }
    }

    fn skip_whitespace(&mut self) {
        let rest = self.rest();
        let end = rest
            .bytes()
            .position(|byte| !byte.is_ascii_whitespace())
            .unwrap_or(rest.len());
        self.bump(end);
    }

    /// Skips whitespace, comments and processing instructions between elements.
    fn skip_misc(&mut self) -> Result<(), String> {
        loop {
            self.skip_whitespace();
            if self.starts_with("<?") {
                self.skip_until("?>")?;
            } else if self.starts_with("<!--") {
                self.skip_until("-->")?;
            } else if self.starts_with("<!") {
                return Err(self.error("declarations (DOCTYPE, CDATA) are not supported"));
            } else {
                return Ok(());
            }
        }
    }

    fn skip_until(&mut self, terminator: &str) -> Result<(), String> {
        let rest = self.rest();
        let end = rest
            .find(terminator)
            .ok_or_else(|| self.error(format!("unterminated {terminator:?}")))?;
        self.bump(end + terminator.len());
        Ok(())
    }

    fn read_name(&mut self) -> Result<String, String> {
        let rest = self.rest();
        let end = rest
            .bytes()
            .position(|byte| {
                !(byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b':' | b'-' | b'.'))
            })
            .unwrap_or(rest.len());
        if end == 0 {
            return Err(self.error("expected a name"));
        }
        let name = &rest[..end];
        self.bump(end);
        Ok(name.to_owned())
    }

    fn read_quoted(&mut self) -> Result<String, String> {
        let quote = match self.rest().chars().next() {
            Some(quote @ ('"' | '\'')) => quote,
            _ => return Err(self.error("expected a quoted attribute value")),
        };
        self.bump(1);
        let rest = self.rest();
        let end = rest
            .find(quote)
            .ok_or_else(|| self.error("unterminated attribute value"))?;
        let decoded = self.decode_entities(&rest[..end])?;
        self.bump(end + 1);
        Ok(decoded)
    }

    fn decode_entities(&self, raw: &str) -> Result<String, String> {
        let mut decoded = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(ampersand) = rest.find('&') {
            decoded.push_str(&rest[..ampersand]);
            let after = &rest[ampersand + 1..];
            let Some(semicolon) = after.find(';') else {
                return Err(self.error("`&` without a closing `;`"));
            };
            let entity = &after[..semicolon];
            decoded.push(match entity {
                "lt" => '<',
                "gt" => '>',
                "amp" => '&',
                "quot" => '"',
                "apos" => '\'',
                other => return Err(self.error(format!("unknown entity &{other};"))),
            });
            rest = &after[semicolon + 1..];
        }
        decoded.push_str(rest);
        Ok(decoded)
    }

    fn parse_element(&mut self) -> Result<Element, String> {
        self.expect("<")?;
        let name = self.read_name()?;
        let mut attributes = Vec::new();
        loop {
            self.skip_whitespace();
            if self.starts_with("/>") {
                self.bump(2);
                return Ok(Element {
                    name,
                    attributes,
                    children: Vec::new(),
                    text: String::new(),
                });
            }
            if self.starts_with(">") {
                self.bump(1);
                break;
            }
            if self.at_end() {
                return Err(self.error(format!("unclosed start tag <{name}>")));
            }
            let attribute = self.read_name()?;
            self.skip_whitespace();
            self.expect("=")?;
            self.skip_whitespace();
            let value = self.read_quoted()?;
            attributes.push((attribute, value));
        }
        let mut children = Vec::new();
        let mut text = String::new();
        loop {
            let rest = self.rest();
            let Some(open) = rest.find('<') else {
                return Err(self.error(format!("unclosed element <{name}>")));
            };
            if open > 0 {
                let decoded = self.decode_entities(&rest[..open])?;
                text.push_str(&decoded);
                self.bump(open);
            }
            if self.starts_with("</") {
                self.bump(2);
                let closing = self.read_name()?;
                if closing != name {
                    return Err(self.error(format!(
                        "mismatched end tag </{closing}>, expected </{name}>"
                    )));
                }
                self.skip_whitespace();
                self.expect(">")?;
                return Ok(Element {
                    name,
                    attributes,
                    children,
                    text,
                });
            }
            if self.starts_with("<!--") || self.starts_with("<?") {
                self.skip_misc()?;
                continue;
            }
            children.push(self.parse_element()?);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_xml_reader_handles_attributes_text_and_entities() {
        let document = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- a comment before the root -->
<Spec Order="-1" Note='two'>
    <Name>AMD &amp; friends</Name>
    <Pair key="a">alpha &lt;beta&gt; &quot;gamma&quot; &apos;delta&apos;</Pair>
    <Empty/>
    <Nested><Inner>text</Inner>tail</Nested>
    <!-- a comment inside -->
</Spec>
"#;

        let root = parse(document).expect("the document parses");
        assert_eq!(root.name, "Spec");
        assert_eq!(root.attribute("Order"), Some("-1"));
        assert_eq!(root.attribute("Note"), Some("two"));
        assert_eq!(root.attribute("missing"), None);
        assert_eq!(
            root.children.len(),
            4,
            "comments and whitespace are not elements"
        );

        let name = root.child("Name").expect("Name child");
        assert_eq!(name.text(), "AMD & friends");

        let pair = root.child("Pair").expect("Pair child");
        assert_eq!(pair.attribute("key"), Some("a"));
        assert_eq!(pair.text(), "alpha <beta> \"gamma\" 'delta'");

        let empty = root.child("Empty").expect("Empty child");
        assert!(empty.children.is_empty());
        assert_eq!(empty.text(), "");

        let nested = root.child("Nested").expect("Nested child");
        assert_eq!(nested.text(), "tail");
        assert_eq!(nested.child("Inner").expect("Inner child").text(), "text");
    }

    #[test]
    fn the_xml_reader_rejects_malformed_input_with_a_line() {
        for (document, reason) in [
            ("<a>\n<b>\n</a>", "mismatched end tag"),
            ("<a>\n<b></b>", "unclosed element"),
            ("<a>&bogus;</a>", "unknown entity"),
            (
                "<!DOCTYPE a><a/>",
                "declarations (DOCTYPE, CDATA) are not supported",
            ),
            ("<a x=1/>", "quoted attribute"),
            ("<a/><b/>", "after the root"),
        ] {
            let error = parse(document).expect_err(reason);
            assert!(error.contains("line "), "{reason}: {error}");
            // The reason must be the reader's own diagnostic, not incidental text that
            // happens to contain the phrase.
            assert!(
                error
                    .to_ascii_lowercase()
                    .contains(&reason.to_ascii_lowercase()),
                "{reason}: {error}"
            );
        }
    }
}
