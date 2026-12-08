//! JSON text read so that whatever is hashed from it agrees with the drone's Python `json.loads`.
//!
//! serde_json reads an integer literal past 64 bits as the nearest `f64` and the literal `-0` as the
//! float `-0.0`. Python keeps both as `int`. Canonical JSON then writes `1.8446744073709552e+19` and
//! `-0.0` where Python writes `18446744073709551616` and `0`, so one text gives two digests, and two
//! texts the drone tells apart (`18446744073709551616` and `1.8446744073709552e19`) give one. This reader
//! refuses those literals instead of carrying arbitrary precision integers. Every integer it accepts
//! fits `i64` or `u64` and reads exactly. It also refuses a key twice in one object, because parsers
//! disagree on which one wins, and NaN, infinities, and floats that overflow, which Python's canonical
//! JSON refuses.
//!
//! Use [`parse`] for any JSON text whose content is hashed or signed: release manifests, config
//! documents, signature documents.

use std::cell::{Cell, RefCell};
use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrictJsonError {
    /// Not one JSON value in UTF-8, or a number Python's canonical JSON refuses.
    Syntax(String),
    DuplicateKey(String),
    /// An integer literal outside `i64` and `u64`.
    IntegerOutOfRange(String),
    /// The integer literal `-0`.
    NegativeZeroInteger,
    /// More values than the cap [`parse_object_capped`] was given.
    TooManyValues(usize),
}

impl fmt::Display for StrictJsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(message) => write!(f, "not strict JSON: {message}"),
            Self::DuplicateKey(key) => write!(f, "key {key:?} appears twice in one object"),
            Self::IntegerOutOfRange(literal) => {
                write!(f, "integer {literal} does not fit 64 bits")
            }
            Self::NegativeZeroInteger => f.write_str("the integer -0 has no exact reading"),
            Self::TooManyValues(cap) => write!(f, "more than {cap} values"),
        }
    }
}

impl std::error::Error for StrictJsonError {}

/// Reads one JSON value. A leading UTF-8 BOM is refused, as Python's `json.loads` refuses it.
pub fn parse(text: &[u8]) -> Result<Value, StrictJsonError> {
    parse_capped(text, usize::MAX)
}

/// [`parse`], and the value must be an object.
pub fn parse_object(text: &[u8]) -> Result<Map<String, Value>, StrictJsonError> {
    parse_object_capped(text, usize::MAX)
}

/// [`parse_object`] that stops at the value after the first `max_values`, counting every
/// scalar, array, and object at any depth. Use it for untrusted files: a `Value` costs tens of
/// bytes per value on top of its text, so text of tiny values otherwise grows many times in memory.
pub fn parse_object_capped(
    text: &[u8],
    max_values: usize,
) -> Result<Map<String, Value>, StrictJsonError> {
    match parse_capped(text, max_values)? {
        Value::Object(map) => Ok(map),
        _ => Err(StrictJsonError::Syntax("not a JSON object".to_owned())),
    }
}

fn parse_capped(text: &[u8], max_values: usize) -> Result<Value, StrictJsonError> {
    let reader = Reader {
        duplicate: RefCell::new(None),
        values_left: Cell::new(max_values),
        over_cap: Cell::new(false),
    };
    let mut deserializer = serde_json::Deserializer::from_slice(text);
    let value = UniqueKeys(&reader)
        .deserialize(&mut deserializer)
        .and_then(|value| deserializer.end().map(|()| value))
        .map_err(|error| match reader.duplicate.take() {
            Some(key) => StrictJsonError::DuplicateKey(key),
            None if reader.over_cap.get() => StrictJsonError::TooManyValues(max_values),
            None => StrictJsonError::Syntax(error.to_string()),
        })?;
    check_integer_literals(text)?;
    Ok(value)
}

/// Runs over text serde_json already accepted, so every number token outside a string is valid JSON.
fn check_integer_literals(text: &[u8]) -> Result<(), StrictJsonError> {
    let mut at = 0;
    while let Some(&byte) = text.get(at) {
        match byte {
            b'"' => {
                at += 1;
                while let Some(&byte) = text.get(at) {
                    at += if byte == b'\\' { 2 } else { 1 };
                    if byte == b'"' {
                        break;
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = at;
                while text
                    .get(at)
                    .is_some_and(|b| matches!(b, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'))
                {
                    at += 1;
                }
                check_number(&text[start..at])?;
            }
            _ => at += 1,
        }
    }
    Ok(())
}

fn check_number(literal: &[u8]) -> Result<(), StrictJsonError> {
    if literal.iter().any(|b| matches!(b, b'.' | b'e' | b'E')) {
        return Ok(());
    }
    let literal = std::str::from_utf8(literal).expect("number tokens are ASCII");
    if literal == "-0" {
        return Err(StrictJsonError::NegativeZeroInteger);
    }
    let fits = if literal.starts_with('-') {
        literal.parse::<i64>().is_ok()
    } else {
        literal.parse::<u64>().is_ok()
    };
    if fits {
        Ok(())
    } else {
        Err(StrictJsonError::IntegerOutOfRange(literal.to_owned()))
    }
}

/// What one parse found that serde_json's error cannot carry.
struct Reader {
    /// The first repeated key, so [`parse`] can name it.
    duplicate: RefCell<Option<String>>,
    values_left: Cell<usize>,
    over_cap: Cell<bool>,
}

#[derive(Clone, Copy)]
struct UniqueKeys<'a>(&'a Reader);

impl<'de> DeserializeSeed<'de> for UniqueKeys<'_> {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        let Some(left) = self.0.values_left.get().checked_sub(1) else {
            self.0.over_cap.set(true);
            return Err(de::Error::custom("too many values"));
        };
        self.0.values_left.set(left);
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UniqueKeys<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(self)? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if object.contains_key(&key) {
                *self.0.duplicate.borrow_mut() = Some(key);
                return Err(de::Error::custom("duplicate key"));
            }
            let value = map.next_value_seed(self)?;
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }
}
