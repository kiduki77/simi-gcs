/// The shortest decimal digits that read back as the same `f64`, and where the point goes:
/// `|value| = 0.digits × 10^point`. Python's `repr` and ECMAScript's `Number::toString` both start from
/// these digits and differ only in layout.
pub(crate) struct Shortest {
    pub digits: String,
    pub point: i32,
}

/// Python's dtoa breaks an exact tie between two shortest candidates to the even digit
/// (1874188438152464.25 prints as ...464.2). Ryu does the same. std's `{:e}` prints ...464.3.
pub(crate) fn shortest(value: f64) -> Shortest {
    let mut buffer = ryu::Buffer::new();
    let text = buffer.format_finite(value.abs());
    let (mantissa, exponent) = match text.split_once('e') {
        Some((mantissa, exponent)) => (
            mantissa,
            exponent.parse::<i32>().expect("ryu exponent is an integer"),
        ),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all = format!("{whole}{fraction}");
    let significant = all.trim_start_matches('0');
    let leading_zeros = (all.len() - significant.len()) as i32;
    let digits = significant.trim_end_matches('0');
    if digits.is_empty() {
        return Shortest {
            digits: "0".to_owned(),
            point: 1,
        };
    }
    Shortest {
        digits: digits.to_owned(),
        point: whole.len() as i32 - leading_zeros + exponent,
    }
}

pub(crate) fn push_zeros(out: &mut String, count: i32) {
    for _ in 0..count {
        out.push('0');
    }
}
