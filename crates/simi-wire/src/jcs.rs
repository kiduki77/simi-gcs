//! RFC 8785 (JCS) bytes for the mission payload hash, as the old GCS computed it with the `rfc8785`
//! Python package (`gcs-canonical-json/v1`). Numbers use ECMAScript notation, keys sort by UTF-16 code
//! units, and integers outside ±(2^53 − 1) are refused rather than rounded.

use std::fmt::{self, Write as _};

use serde::Serialize;
use serde_json::{Number, Value};
use sha2::{Digest, Sha256};

use crate::canonical::CanonicalError;
use crate::decimal::{Shortest, push_zeros, shortest};
use crate::writer::{Dialect, write_json};

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JcsError {
    /// The value cannot be hashed at all. Same rules as the canonical form.
    Value(CanonicalError),
    /// An integer a double cannot hold exactly. The `rfc8785` package raises `IntegerDomainError`.
    UnsafeInteger(Number),
}

impl fmt::Display for JcsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(error) => error.fmt(f),
            Self::UnsafeInteger(number) => {
                write!(f, "{number} is outside the JCS safe integer range")
            }
        }
    }
}

impl std::error::Error for JcsError {}

impl From<CanonicalError> for JcsError {
    fn from(error: CanonicalError) -> Self {
        Self::Value(error)
    }
}

const ECMASCRIPT: Dialect<JcsError> = Dialect {
    key_order: |a, b| a.encode_utf16().cmp(b.encode_utf16()),
    write_number,
};

pub fn to_jcs(value: &Value) -> Result<String, JcsError> {
    write_json(&ECMASCRIPT, value)
}

/// sha256 of a mission payload's JCS bytes, the old `payload_sha256`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PayloadHash([u8; 32]);

impl PayloadHash {
    pub fn of<T: Serialize + ?Sized>(value: &T) -> Result<Self, JcsError> {
        let jcs = to_jcs(&crate::strict::to_value(value)?)?;
        Ok(Self(Sha256::digest(jcs.as_bytes()).into()))
    }
}

impl fmt::Display for PayloadHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

fn write_number(out: &mut String, number: &Number) -> Result<(), JcsError> {
    if let Some(int) = number.as_i64() {
        if int.unsigned_abs() > MAX_SAFE_INTEGER {
            return Err(JcsError::UnsafeInteger(number.clone()));
        }
        write!(out, "{int}").expect("writing to a String cannot fail");
    } else if number.is_u64() {
        // as_i64 failed, so the value is above i64::MAX and far past the safe range.
        return Err(JcsError::UnsafeInteger(number.clone()));
    } else {
        let float = number
            .as_f64()
            .filter(|float| float.is_finite())
            .ok_or(CanonicalError::NonFiniteFloat)?;
        write_ecmascript_float(out, float);
    }
    Ok(())
}

/// ECMA-262 `Number::toString(x)` for finite `x`, with `-0` written as `0` (RFC 8785 section 3.2.2.3).
fn write_ecmascript_float(out: &mut String, value: f64) {
    if value == 0.0 {
        out.push('0');
        return;
    }
    if value < 0.0 {
        out.push('-');
    }
    let Shortest { digits, point } = shortest(value);
    let len = digits.len() as i32;
    if len <= point && point <= 21 {
        out.push_str(&digits);
        push_zeros(out, point - len);
    } else if 0 < point && point <= 21 {
        let (whole, fraction) = digits.split_at(point as usize);
        out.push_str(whole);
        out.push('.');
        out.push_str(fraction);
    } else if -6 < point && point <= 0 {
        out.push_str("0.");
        push_zeros(out, -point);
        out.push_str(&digits);
    } else {
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let exponent = point - 1;
        let sign = if exponent < 0 { '-' } else { '+' };
        write!(out, "e{sign}{}", exponent.unsigned_abs()).expect("writing to a String cannot fail");
    }
}
