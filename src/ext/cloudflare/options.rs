//! The options object of a challenge page, read the way the reference flow's
//! `json5.parse(script, consume_trailing=False)` reads it and written back the
//! way its `json.dumps` writes it.
//!
//! The reference flow reads `window._cf_chl_opt` with Python's `json5`, whose
//! objects keep their keys in source order at every depth, stopping where the
//! object ends, and re-encodes it with
//! `json.dumps(options, separators=(",", ":"), allow_nan=False)`. The `json5`
//! crate parses a complete text only, so [`object_end`] finds where the
//! object ends first. A `serde_json::Value` would not keep the rest either: it
//! sorts the keys of a nested object, since `serde_json::Map` keeps source
//! order only under the `preserve_order` feature, which would switch it for
//! every crate in the caller's build too, and it turns `NaN` and `Infinity`
//! into `null`. The object is read into an [`OptionValue`] instead, which keeps
//! what Python keeps.
//!
//! Two numbers still cannot match, because `json5` hands them over as floats:
//! an integer beyond 64 bits, which Python keeps exact, and `-0`, which Python
//! reads as the integer `0`. A challenge page carries neither.

use std::fmt::{self, Write as _};

use indexmap::IndexMap;
use serde::de::{self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

/// How deeply arrays and objects may nest inside the options object.
///
/// `json5` reads nested values by recursion and sets no limit of its own: a
/// page nested deeply enough would overflow the stack, which aborts the whole
/// process. The reference flow fails the run on Python's `RecursionError`
/// instead, and so does this limit.
const MAX_DEPTH: usize = 512;

/// One value of the options object, as Python's `json5` reads it.
#[derive(Debug)]
pub(super) enum OptionValue {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// An integer, kept exact.
    Integer(i128),
    /// A float, `Infinity` and `NaN` included; writing one of those fails.
    Float(f64),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<OptionValue>),
    /// An object, its members in source order.
    Object(IndexMap<String, OptionValue>),
}

impl<'de> Deserialize<'de> for OptionValue {
    /// Reads a member of the options object, one level inside it.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Nested { depth: 1 }.deserialize(deserializer)
    }
}

/// Reads one value `depth` levels inside arrays and objects.
#[derive(Clone, Copy)]
struct Nested {
    /// How many arrays and objects enclose the value.
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for Nested {
    type Value = OptionValue;

    /// Fails past [`MAX_DEPTH`] before `json5` recurses any further.
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<OptionValue, D::Error> {
        if self.depth > MAX_DEPTH {
            return Err(de::Error::custom(format!(
                "nested more than {MAX_DEPTH} levels deep"
            )));
        }
        deserializer.deserialize_any(OptionVisitor { depth: self.depth })
    }
}

/// Builds an [`OptionValue`] from what `json5` reads.
struct OptionVisitor {
    /// How many arrays and objects enclose the value.
    depth: usize,
}

impl OptionVisitor {
    /// The reader of a value inside the array or object this visitor reads.
    fn inner(&self) -> Nested {
        Nested {
            depth: self.depth + 1,
        }
    }
}

impl<'de> Visitor<'de> for OptionVisitor {
    type Value = OptionValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON5 value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<OptionValue, E> {
        Ok(OptionValue::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<OptionValue, E> {
        Ok(OptionValue::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<OptionValue, E> {
        Ok(OptionValue::Integer(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<OptionValue, E> {
        Ok(OptionValue::Integer(value.into()))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<OptionValue, E> {
        Ok(OptionValue::Float(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<OptionValue, E> {
        Ok(OptionValue::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<OptionValue, E> {
        Ok(OptionValue::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<OptionValue, A::Error> {
        let mut array = Vec::new();
        while let Some(item) = items.next_element_seed(self.inner())? {
            array.push(item);
        }
        Ok(OptionValue::Array(array))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<OptionValue, A::Error> {
        let mut object = IndexMap::new();
        // A repeated key keeps its first place and takes its last value, as in
        // a Python dict.
        while let Some(key) = members.next_key::<String>()? {
            let value = members.next_value_seed(self.inner())?;
            object.insert(key, value);
        }
        Ok(OptionValue::Object(object))
    }
}

impl OptionValue {
    /// Appends the value to `json` as `json.dumps` writes it.
    fn write_to(&self, json: &mut String) -> Result<(), String> {
        match self {
            Self::Null => json.push_str("null"),
            Self::Bool(value) => json.push_str(if *value { "true" } else { "false" }),
            Self::Integer(value) => {
                // Writing to a String cannot fail.
                let _ = write!(json, "{value}");
            }
            Self::Float(value) => json.push_str(&python_float(*value)?),
            Self::String(value) => write_string(json, value),
            Self::Array(items) => {
                json.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        json.push(',');
                    }
                    item.write_to(json)?;
                }
                json.push(']');
            }
            Self::Object(members) => write_object(json, members)?,
        }
        Ok(())
    }
}

/// Writes an options object as compact JSON, the way the reference flow's
/// `json.dumps(options, separators=(",", ":"), allow_nan=False)` writes it.
///
/// Fails on `Infinity` and `NaN`, which that call refuses.
pub(super) fn compact(options: &IndexMap<String, OptionValue>) -> Result<String, String> {
    let mut json = String::new();
    write_object(&mut json, options)?;
    Ok(json)
}

/// Appends an object to `json`, its members in order.
fn write_object(json: &mut String, members: &IndexMap<String, OptionValue>) -> Result<(), String> {
    json.push('{');
    for (index, (key, value)) in members.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        write_string(json, key);
        json.push(':');
        value.write_to(json)?;
    }
    json.push('}');
    Ok(())
}

/// Appends a string literal to `json`, escaped as `json.dumps` escapes it with
/// its default `ensure_ascii=True`: a quote, a backslash and the usual control
/// characters by name, and everything else outside printable ASCII as
/// `\uXXXX`, a UTF-16 surrogate pair beyond the BMP.
fn write_string(json: &mut String, value: &str) {
    json.push('"');
    for character in value.chars() {
        match character {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            '\u{8}' => json.push_str("\\b"),
            '\u{c}' => json.push_str("\\f"),
            ' '..='~' => json.push(character),
            _ => {
                let mut units = [0_u16; 2];
                for unit in character.encode_utf16(&mut units) {
                    // Writing to a String cannot fail.
                    let _ = write!(json, "\\u{unit:04x}");
                }
            }
        }
    }
    json.push('"');
}

/// Writes a float as Python's `repr` does: the shortest digits that read back
/// the same, in exponent form when the exponent is below -4 or at least 16,
/// and with `.0` when nothing else marks it as a float.
///
/// Fails on `Infinity` and `NaN`, which JSON cannot hold.
fn python_float(value: f64) -> Result<String, String> {
    if !value.is_finite() {
        return Err(format!("{value} is out of range for JSON"));
    }
    // Rust writes the shortest digits that read back the same, in both forms.
    let scientific = format!("{value:e}");
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent = exponent.parse::<i32>().unwrap_or_default();
    if !(-4..16).contains(&exponent) {
        // Python signs the exponent and gives it at least two digits.
        let sign = if exponent < 0 { '-' } else { '+' };
        return Ok(format!("{digits}e{sign}{:02}", exponent.unsigned_abs()));
    }
    let fixed = format!("{value}");
    Ok(if fixed.contains('.') {
        fixed
    } else {
        fixed + ".0"
    })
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

/// Decodes a quoted JavaScript string literal into its value, as the
/// reference flow's `json5.parse` of one does.
pub(super) fn decode_string(literal: &str) -> Result<String, String> {
    json5::from_str::<String>(literal).map_err(|error| error.to_string())
}
