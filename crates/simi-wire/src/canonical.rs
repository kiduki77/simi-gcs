//! The drone's canonical JSON (`dxsky_common/canonical_json.py`):
//! `json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False)`,
//! UTF-8, then sha256. Config digests and model release digests hash these bytes. It is not RFC 8785.

use std::fmt::{self, Write as _};
use std::str::FromStr;

use serde::Serialize;
use serde_json::{Number, Value};
use sha2::{Digest, Sha256};

use crate::decimal::{Shortest, push_zeros, shortest};
use crate::digest::{ParseDigestError, parse_hex, write_hex};
use crate::writer::{Dialect, write_json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalError {
    /// NaN or an infinity. Python refuses them with `allow_nan=False`.
    NonFiniteFloat,
    /// A map key that does not serialize as a string. Python sorts such keys by their original value,
    /// which a string-keyed JSON object cannot reproduce.
    NonStringKey,
    /// An `f32`. Widening it to `f64` changes its digits (`0.1f32` writes as `0.10000000149011612`), so
    /// the bytes would not match the `0.1` a serializer puts on the wire. Wire types use `f64`, as the
    /// drone's pydantic models do.
    F32,
    /// The value's `Serialize` impl failed.
    Serialize(String),
}

impl fmt::Display for CanonicalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFiniteFloat => f.write_str("NaN and infinities have no canonical JSON form"),
            Self::NonStringKey => f.write_str("canonical JSON object keys must be strings"),
            Self::F32 => f.write_str("f32 has no canonical JSON form; use f64"),
            Self::Serialize(message) => write!(f, "value does not serialize: {message}"),
        }
    }
}

impl std::error::Error for CanonicalError {}

impl serde::ser::Error for CanonicalError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::Serialize(message.to_string())
    }
}

const PYTHON: Dialect<CanonicalError> = Dialect {
    // UTF-8 byte order is code point order, which is how Python sorts str keys.
    key_order: str::cmp,
    write_number,
};

/// Bytes match Python for every `Value`. Parsing JSON text into a `Value` can lose what Python keeps:
/// serde_json reads the integer `-0` as the float `-0.0` and integers beyond 64 bits as floats, where
/// Python keeps `int`. Read hashed text with [`crate::strict_text::parse`], which refuses both.
pub fn to_canonical(value: &Value) -> Result<String, CanonicalError> {
    write_json(&PYTHON, value)
}

/// Canonical JSON of any `Serialize` value, refusing what Python's `json.dumps` refuses: NaN,
/// infinities, non-string map keys, and `f32`.
///
/// Map order never matters. Every object is sorted by the writer, so a `HashMap<String, _>` gives the
/// same bytes as a `BTreeMap`, as a Python `dict` does under `sort_keys`. Two shapes still produce bytes
/// where Python raises `TypeError`, because serde hands them over as plain sequences: a `HashSet` or
/// `BTreeSet` becomes an array (in a `HashSet`'s per-run iteration order), and `&[u8]`, `Vec<u8>`, or
/// serde bytes become an array of integers. Keep sets and raw bytes out of wire types.
pub fn canonical_json<T: Serialize + ?Sized>(value: &T) -> Result<String, CanonicalError> {
    to_canonical(&crate::strict::to_value(value)?)
}

/// sha256 of a value's canonical JSON bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentHash([u8; 32]);

impl ContentHash {
    /// Hashes [`canonical_json`], with the same input rules.
    pub fn of<T: Serialize + ?Sized>(value: &T) -> Result<Self, CanonicalError> {
        Ok(Self(Sha256::digest(canonical_json(value)?).into()))
    }

    /// Hashes [`to_canonical`]. Unlike [`Self::of`], it does not copy the `Value` first, which
    /// matters for a large parsed file.
    pub fn of_value(value: &Value) -> Result<Self, CanonicalError> {
        Ok(Self(Sha256::digest(to_canonical(value)?).into()))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl FromStr for ContentHash {
    type Err = ParseDigestError;

    fn from_str(text: &str) -> Result<Self, ParseDigestError> {
        parse_hex(text).map(Self)
    }
}

/// Integers print as integers at any size serde_json holds. Python keeps `int` and `float` apart the
/// same way, so `1` and `1.0` hash differently on both sides.
fn write_number(out: &mut String, number: &Number) -> Result<(), CanonicalError> {
    if let Some(int) = number.as_i64() {
        write!(out, "{int}").expect("writing to a String cannot fail");
    } else if let Some(int) = number.as_u64() {
        write!(out, "{int}").expect("writing to a String cannot fail");
    } else {
        let float = number
            .as_f64()
            .filter(|float| float.is_finite())
            .ok_or(CanonicalError::NonFiniteFloat)?;
        write_python_float(out, float);
    }
    Ok(())
}

/// `float.__repr__`: fixed notation for 1e-4 <= |x| < 1e16 with at least one digit after the point,
/// otherwise `d.ddde±XX` with a signed exponent of at least two digits.
fn write_python_float(out: &mut String, value: f64) {
    if value.is_sign_negative() {
        out.push('-');
    }
    let Shortest { digits, point } = shortest(value);
    let len = digits.len() as i32;
    if point <= -4 || point > 16 {
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let exponent = point - 1;
        let sign = if exponent < 0 { '-' } else { '+' };
        write!(out, "e{sign}{:02}", exponent.unsigned_abs())
            .expect("writing to a String cannot fail");
    } else if point <= 0 {
        out.push_str("0.");
        push_zeros(out, -point);
        out.push_str(&digits);
    } else if point >= len {
        out.push_str(&digits);
        push_zeros(out, point - len);
        out.push_str(".0");
    } else {
        let (whole, fraction) = digits.split_at(point as usize);
        out.push_str(whole);
        out.push('.');
        out.push_str(fraction);
    }
}
