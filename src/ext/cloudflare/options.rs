//! The options object of a challenge page, read in source order and written
//! back the way the reference flow writes it.
//!
//! The reference flow reads `window._cf_chl_opt` with Python's `json5`, whose
//! objects keep their keys in source order at every depth, and re-encodes it
//! with `json.dumps(options, separators=(",", ":"), allow_nan=False)`. A
//! `serde_json::Value` would not do the same: it sorts the keys of a nested
//! object, since `serde_json::Map` keeps source order only under the
//! `preserve_order` feature, which would switch it for every crate in the
//! caller's build too, and it turns `NaN` and `Infinity` into `null`. The
//! object is read into an [`OptionValue`] instead, which keeps what Python
//! keeps.
//!
//! Two numbers still cannot match, because `json5` hands them over as floats:
//! an integer beyond 64 bits, which Python keeps exact, and `-0`, which Python
//! reads as the integer `0`. A challenge page carries neither.

use std::fmt::{self, Write as _};

use indexmap::IndexMap;
use serde::de::{self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

/// How deeply arrays and objects may nest inside the options object, as in the
/// Go and JS SDKs.
///
/// `json5` reads nested values by recursion and sets no limit of its own: a
/// hostile page nested deeply enough would overflow the stack, which aborts
/// the whole process rather than failing the run.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads `source` the way the page parser reads the options object, then
    /// writes it back.
    fn round_trip(source: &str) -> Result<String, String> {
        let value: OptionValue = json5::from_str(source).map_err(|error| error.to_string())?;
        let mut json = String::new();
        value.write_to(&mut json)?;
        Ok(json)
    }

    // Every expectation below is what the reference flow's json5 and json.dumps
    // produce for the same source.

    #[test]
    fn nested_objects_keep_their_source_order() {
        assert_eq!(
            round_trip(
                "{cRq: {ru: 'a', ra: 'b', d: 'c', t: 'd', c: 0, m: 'e'}, z: [{b: 1, a: 2}]}"
            )
            .as_deref(),
            Ok(r#"{"cRq":{"ru":"a","ra":"b","d":"c","t":"d","c":0,"m":"e"},"z":[{"b":1,"a":2}]}"#)
        );
    }

    #[test]
    fn a_repeated_key_keeps_its_first_place_and_its_last_value() {
        assert_eq!(
            round_trip("{a: 1, b: 2, a: 3}").as_deref(),
            Ok(r#"{"a":3,"b":2}"#)
        );
    }

    #[test]
    fn the_other_values_are_written_as_json() {
        assert_eq!(
            round_trip("{a: null, b: true, c: false, d: {}, e: []}").as_deref(),
            Ok(r#"{"a":null,"b":true,"c":false,"d":{},"e":[]}"#)
        );
    }

    #[test]
    fn numbers_are_written_as_python_writes_them() {
        for (source, want) in [
            ("0", "0"),
            ("+7", "7"),
            ("0x1F", "31"),
            ("-0xff", "-255"),
            ("9007199254740993", "9007199254740993"),
            ("-9223372036854775808", "-9223372036854775808"),
            ("18446744073709551615", "18446744073709551615"),
            ("1.5", "1.5"),
            (".5", "0.5"),
            ("5.", "5.0"),
            ("1e3", "1000.0"),
            ("2.5E-3", "0.0025"),
            ("1e15", "1000000000000000.0"),
            ("1e16", "1e+16"),
            ("1e-5", "1e-05"),
            ("-0.0", "-0.0"),
            ("0.1", "0.1"),
            ("123.456e2", "12345.6"),
            ("1.7976931348623157e308", "1.7976931348623157e+308"),
            ("5e-324", "5e-324"),
            (
                "[0, -1, 0.25, 0x10, 3e2, 2.0e0]",
                "[0,-1,0.25,16,300.0,2.0]",
            ),
        ] {
            assert_eq!(round_trip(source).as_deref(), Ok(want), "{source}");
        }
    }

    #[test]
    fn a_number_json_cannot_hold_fails_the_write() {
        for source in ["{a: NaN}", "{a: Infinity}", "{a: -Infinity}", "{a: 1e999}"] {
            let result = round_trip(source);
            assert!(
                matches!(&result, Err(error) if error.contains("out of range for JSON")),
                "{source}: {result:?}"
            );
        }
    }

    #[test]
    fn nesting_past_the_limit_fails_rather_than_overflowing_the_stack() {
        /// Reads an options object with `depth` arrays nested in a member, on a
        /// thread with the 2 MiB stack a tokio worker has.
        fn nested(depth: usize) -> Result<(), String> {
            let source = format!("{{a: {}{}}}", "[".repeat(depth), "]".repeat(depth));
            std::thread::Builder::new()
                .stack_size(2 * 1024 * 1024)
                .spawn(move || {
                    json5::from_str::<IndexMap<String, OptionValue>>(&source)
                        .map(drop)
                        .map_err(|error| error.to_string())
                })
                .expect("spawn the reading thread")
                .join()
                .expect("the reading thread returns")
        }

        assert_eq!(nested(MAX_DEPTH), Ok(()));
        for depth in [MAX_DEPTH + 1, 100_000] {
            let result = nested(depth);
            assert!(
                matches!(&result, Err(error) if error.contains("nested more than 512 levels deep")),
                "{depth}: {result:?}"
            );
        }
    }

    #[test]
    fn strings_are_escaped_as_python_escapes_them() {
        let mut json = String::new();
        write_string(&mut json, "q\"b\\s/\u{8}\u{c}\n\r\t\u{1}\u{7f} é 😀");
        assert_eq!(
            json,
            r#""q\"b\\s/\b\f\n\r\t\u0001\u007f \u00e9 \ud83d\ude00""#
        );
    }
}
