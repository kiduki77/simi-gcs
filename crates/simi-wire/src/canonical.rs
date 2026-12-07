//! The drone's canonical JSON (`dxsky_common/canonical_json.py`):
//! `json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False)`,
//! UTF-8, then sha256. Config digests and model release digests hash these bytes. It is not RFC 8785.

use std::fmt::{self, Write as _};

use serde::Serialize;
use serde_json::{Number, Value};
use sha2::{Digest, Sha256};

use crate::decimal::{Shortest, push_zeros, shortest};
use crate::writer::{Dialect, write_json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalError {
    /// NaN or an infinity. Python refuses them with `allow_nan=False`.
    NonFiniteFloat,
    /// A map key that does not serialize as a string. Python sorts such keys by their original value,
    /// which a string-keyed JSON object cannot reproduce.
    NonStringKey,
    /// The value's `Serialize` impl failed.
    Serialize(String),
}

impl fmt::Display for CanonicalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFiniteFloat => f.write_str("NaN and infinities have no canonical JSON form"),
            Self::NonStringKey => f.write_str("canonical JSON object keys must be strings"),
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
/// Python keeps `int`. Python's `json.dumps` never writes `-0`, and no integer in the drone vectors
/// passes 64 bits.
pub fn to_canonical(value: &Value) -> Result<String, CanonicalError> {
    write_json(&PYTHON, value)
}

/// sha256 of a value's canonical JSON bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentHash([u8; 32]);

impl ContentHash {
    pub fn of<T: Serialize + ?Sized>(value: &T) -> Result<Self, CanonicalError> {
        let canonical = to_canonical(&crate::strict::to_value(value)?)?;
        Ok(Self(Sha256::digest(canonical.as_bytes()).into()))
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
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
