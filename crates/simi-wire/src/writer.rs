//! Compact JSON writer shared by the canonical form and JCS. They differ only in key order and numbers.

use std::cmp::Ordering;
use std::fmt::Write as _;

use serde_json::{Number, Value};

pub(crate) struct Dialect<E> {
    pub key_order: fn(&str, &str) -> Ordering,
    pub write_number: fn(&mut String, &Number) -> Result<(), E>,
}

pub(crate) fn write_json<E>(dialect: &Dialect<E>, value: &Value) -> Result<String, E> {
    let mut out = String::new();
    write_value(dialect, &mut out, value)?;
    Ok(out)
}

fn write_value<E>(dialect: &Dialect<E>, out: &mut String, value: &Value) -> Result<(), E> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => (dialect.write_number)(out, number)?,
        Value::String(string) => write_string(out, string),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(dialect, out, item)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            // Sorted here, not by the map, so serde_json's preserve_order feature cannot change the bytes.
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_unstable_by(|a, b| (dialect.key_order)(a.0, b.0));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(out, key);
                out.push(':');
                write_value(dialect, out, item)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Python's `json` string escaping with `ensure_ascii=False`, which RFC 8785 shares: `"` and `\`,
/// the five short control escapes, `\u00xx` in lowercase hex for other C0 controls, everything else raw.
fn write_string(out: &mut String, string: &str) {
    out.push('"');
    for ch in string.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\u{00}'..='\u{1f}' => {
                write!(out, "\\u{:04x}", u32::from(ch)).expect("writing to a String cannot fail");
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
}
