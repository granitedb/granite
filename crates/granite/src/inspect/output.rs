//! The output of `granite inspect`: one tree of values, rendered as text or
//! as JSON, so both formats always carry the same fields.

use std::fmt::Write;

/// A value of the output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    None,
    Bool(bool),
    Number(u64),
    Text(String),
    List(Vec<Value>),
    Map(Vec<(&'static str, Value)>),
}

impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}

impl From<u64> for Value {
    fn from(n: u64) -> Value {
        Value::Number(n)
    }
}

impl From<u32> for Value {
    fn from(n: u32) -> Value {
        Value::Number(n.into())
    }
}

impl From<u8> for Value {
    fn from(n: u8) -> Value {
        Value::Number(n.into())
    }
}

impl From<usize> for Value {
    fn from(n: usize) -> Value {
        Value::Number(u64::try_from(n).expect("a count fits u64"))
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::Text(s.to_string())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::Text(s)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(o: Option<T>) -> Value {
        o.map_or(Value::None, Into::into)
    }
}

/// A checksum, as 32 hexadecimal digits: JSON numbers do not hold 128 bits.
pub fn checksum(sum: u128) -> Value {
    Value::Text(format!("{sum:032x}"))
}

/// Bytes, such as a key, in hexadecimal.
pub fn bytes(b: &[u8]) -> Value {
    Value::Text(b.iter().fold(String::new(), |mut s, byte| {
        write!(s, "{byte:02x}").expect("a String takes writes");
        s
    }))
}

/// `value` as indented text: a map as `key: value` lines, a list as `- `
/// items, each nesting two more spaces.
pub fn text(value: &Value) -> String {
    let mut out = String::new();
    match value {
        Value::Map(entries) => map_text(&mut out, entries, 0),
        other => {
            out += &scalar_text(other);
            out.push('\n');
        }
    }
    out
}

fn map_text(out: &mut String, entries: &[(&str, Value)], depth: usize) {
    for (key, value) in entries {
        out.push_str(&"  ".repeat(depth));
        out.push_str(key);
        match value {
            Value::Map(inner) if !inner.is_empty() => {
                out.push_str(":\n");
                map_text(out, inner, depth + 1);
            }
            Value::List(items) if !items.is_empty() => {
                out.push_str(":\n");
                list_text(out, items, depth + 1);
            }
            other => {
                out.push_str(": ");
                out.push_str(&scalar_text(other));
                out.push('\n');
            }
        }
    }
}

fn list_text(out: &mut String, items: &[Value], depth: usize) {
    for item in items {
        match item {
            Value::Map(inner) if !inner.is_empty() => {
                // The first entry goes on the dash's line, the rest under it.
                let mut item = String::new();
                map_text(&mut item, inner, depth + 1);
                out.push_str(&"  ".repeat(depth));
                out.push_str("- ");
                out.push_str(&item[2 * (depth + 1)..]);
            }
            other => {
                out.push_str(&"  ".repeat(depth));
                out.push_str("- ");
                out.push_str(&scalar_text(other));
                out.push('\n');
            }
        }
    }
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::None => "none".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Text(s) => s.clone(),
        // A list within a list, such as a schema's groups, goes on one line.
        Value::List(items) => {
            format!(
                "[{}]",
                items.iter().map(scalar_text).collect::<Vec<_>>().join(", ")
            )
        }
        Value::Map(_) => "{}".to_string(),
    }
}

/// `value` as JSON, two spaces per level, ending in a newline.
pub fn json(value: &Value) -> String {
    let mut out = String::new();
    json_into(&mut out, value, 0);
    out.push('\n');
    out
}

fn json_into(out: &mut String, value: &Value, depth: usize) {
    let pad = |out: &mut String, depth: usize| out.push_str(&"  ".repeat(depth));
    match value {
        Value::None => out.push_str("null"),
        Value::Bool(b) => out.push_str(&b.to_string()),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::Text(s) => json_string(out, s),
        Value::List(items) if items.is_empty() => out.push_str("[]"),
        Value::Map(entries) if entries.is_empty() => out.push_str("{}"),
        Value::List(items) => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                pad(out, depth + 1);
                json_into(out, item, depth + 1);
                out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
            }
            pad(out, depth);
            out.push(']');
        }
        Value::Map(entries) => {
            out.push_str("{\n");
            for (i, (key, item)) in entries.iter().enumerate() {
                pad(out, depth + 1);
                json_string(out, key);
                out.push_str(": ");
                json_into(out, item, depth + 1);
                out.push_str(if i + 1 < entries.len() { ",\n" } else { "\n" });
            }
            pad(out, depth);
            out.push('}');
        }
    }
}

fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if u32::from(c) < 0x20 => {
                write!(out, "\\u{:04x}", u32::from(c)).expect("a String takes writes");
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        Value::Map(vec![
            ("output_version", 1u64.into()),
            ("name", "a \"b\"\n".into()),
            ("empty", Value::List(vec![])),
            (
                "items",
                Value::List(vec![
                    Value::Map(vec![("a", 1u64.into()), ("b", Value::None)]),
                    true.into(),
                ]),
            ),
            ("nested", Value::Map(vec![("c", checksum(0xab))])),
        ])
    }

    #[test]
    fn text_nests_maps_and_lists() {
        assert_eq!(
            text(&sample()),
            "output_version: 1\nname: a \"b\"\n\nempty: []\nitems:\n  - a: 1\n    b: none\n  - true\n\
             nested:\n  c: 000000000000000000000000000000ab\n"
        );
    }

    #[test]
    fn text_puts_a_list_within_a_list_on_one_line() {
        let groups = Value::List(vec![
            Value::List(vec![0u64.into()]),
            Value::List(vec![1u64.into(), 2u64.into()]),
        ]);
        assert_eq!(
            text(&Value::Map(vec![("groups", groups)])),
            "groups:\n  - [0]\n  - [1, 2]\n"
        );
    }

    #[test]
    fn json_escapes_and_nests() {
        assert_eq!(
            json(&sample()),
            "{\n  \"output_version\": 1,\n  \"name\": \"a \\\"b\\\"\\n\",\n  \"empty\": [],\n  \
             \"items\": [\n    {\n      \"a\": 1,\n      \"b\": null\n    },\n    true\n  ],\n  \
             \"nested\": {\n    \"c\": \"000000000000000000000000000000ab\"\n  }\n}\n"
        );
        assert_eq!(bytes(&[0, 0xff, 0x10]), Value::Text("00ff10".into()));
    }
}
