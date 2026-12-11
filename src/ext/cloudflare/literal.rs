//! Scanning and decoding the JavaScript literals of a challenge page.
//!
//! A challenge page assigns its options as an object literal inside a script,
//! with more code after it. `json5` parses a complete text only, so the end of
//! the object is found here first, the same way the reference flow's
//! prefix parse stops there.

use std::sync::LazyLock;

use regex::Regex;

use crate::{Error, Result};

/// A single- or double-quoted JavaScript string literal, escapes and line
/// continuations included. The reference flow's `_JS_STRING`.
pub(super) const JS_STRING: &str =
    r#"'(?:\\(?:\r\n|[\s\S])|[^'\\\r\n])*'|"(?:\\(?:\r\n|[\s\S])|[^"\\\r\n])*""#;

/// What follows a value that is only part of a larger expression: comments
/// and whitespace, then an operator, a member access, a call, or `in` /
/// `instanceof`. The reference flow's `_EXPRESSION_SUFFIX`, anchored.
static EXPRESSION_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:\s|//[^\r\n]*|/\*[\s\S]*?\*/)*(?:[.(\[?:,+*/%<>=!&|^\x60-]|\b(?:in|instanceof)\b)",
    )
});

/// Compiles one of the Cloudflare page patterns.
#[expect(
    clippy::expect_used,
    reason = "the patterns are literals in this module and the page module, and their tests compile every one"
)]
pub(super) fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("Cloudflare page patterns are valid")
}

/// The byte index just past the `}` that closes the object literal `source`
/// starts with.
///
/// Braces inside string literals and comments do not count. Returns `None`
/// when `source` does not start with `{` or the object never closes.
pub(super) fn object_end(source: &str) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0_usize;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            quote @ (b'\'' | b'"') => index = closing_quote(bytes, index, quote)?,
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                // A line comment runs to the end of its line.
                index = next_index_of(bytes, index + 2, b"\n")?;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                // A block comment runs to its `*/`; land on the closing `/`.
                index = next_index_of(bytes, index + 2, b"*/")? + 1;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The index of the quote that closes the string literal opened at `start`.
///
/// A backslash escapes whatever follows it, and a CRLF as a whole: that is a
/// line continuation, which the decoder drops. A raw line break ends the
/// search, since a JavaScript string cannot hold one.
fn closing_quote(bytes: &[u8], start: usize, quote: u8) -> Option<usize> {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' if bytes[index + 1..].starts_with(b"\r\n") => index += 3,
            b'\\' => index += 2,
            b'\n' | b'\r' => return None,
            byte if byte == quote => return Some(index),
            _ => index += 1,
        }
    }
    None
}

/// The index where `needle` next starts, at or after `from`.
fn next_index_of(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

/// Whether the text after a value continues an expression, which makes the
/// value something other than a plain assignment.
pub(super) fn continues_expression(rest: &str) -> bool {
    EXPRESSION_SUFFIX.is_match(rest)
}

/// Decodes a quoted JavaScript string literal into its value.
pub(super) fn decode_string(literal: &str) -> Result<String> {
    json5::from_str::<String>(literal).map_err(|error| {
        Error::Cloudflare(format!(
            "`{literal}` is not a JavaScript string literal: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    #[test]
    fn object_end_skips_braces_inside_strings_and_comments() {
        let source = "{a: '}', b: \"{\", /* } */ c: 1, // }\n d: 2} tail";
        let end = object_end(source);
        assert_eq!(
            end.map(|end| &source[..end]),
            Some("{a: '}', b: \"{\", /* } */ c: 1, // }\n d: 2}")
        );
    }

    #[test]
    fn object_end_skips_an_escaped_quote() {
        let source = r"{a: 'it\'s }'} tail";
        assert_eq!(
            object_end(source).map(|end| &source[..end]),
            Some(r"{a: 'it\'s }'}")
        );
    }

    #[test]
    fn object_end_skips_a_line_continuation() {
        // A backslash continues a string over any line break, CRLF included,
        // while a raw one still ends it.
        for line_break in ["\n", "\r", "\r\n"] {
            let source = format!("{{a: 'x\\{line_break}}}'}} tail");
            let end = object_end(&source);
            assert_eq!(
                end.map(|end| &source[..end]),
                Some(source.trim_end_matches(" tail")),
                "{line_break:?}"
            );
        }
        assert_eq!(object_end("{a: 'x\r\n'}"), None);
    }

    #[test]
    fn object_end_rejects_what_is_not_a_closed_object() {
        assert_eq!(object_end("{a: 'x'"), None);
        assert_eq!(object_end("{a: 'x}"), None);
        assert_eq!(object_end("not an object"), None);
    }

    #[test]
    fn an_object_followed_by_an_operator_is_an_expression() {
        for rest in [" .foo", "\n// c\n+ 1", " in x", "/* c */ ? a : b"] {
            assert!(continues_expression(rest), "{rest:?}");
        }
        for rest in [";var a", "\n", "", " instant"] {
            assert!(!continues_expression(rest), "{rest:?}");
        }
    }

    #[test]
    fn js_string_matches_one_whole_literal() {
        let literal = pattern(&format!("^(?:{JS_STRING})"));
        let found = literal.find(r"'a\'b' + 'c'").map(|found| found.as_str());
        assert_eq!(found, Some(r"'a\'b'"));
    }

    #[test]
    fn string_literals_decode_like_json5() -> Result<()> {
        assert_eq!(decode_string(r"'\/?a=1'")?, "/?a=1");
        assert_eq!(decode_string(r#""x\"y""#)?, "x\"y");
        assert_eq!(decode_string(r"'it\'s'")?, "it's");
        assert!(matches!(decode_string("oops"), Err(Error::Cloudflare(_))));
        Ok(())
    }
}
