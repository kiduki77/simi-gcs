//! The one form an instant takes on its way into a route and back out: the audit form,
//! `2026-12-08T09:00:00.000Z`. A route that reads a time and answers with it uses this, and so
//! does the assistant when it decides whether a leaf is a time the model chose.

use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

/// An instant read from caller text, with the text a route answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalInstant {
    unix_ms: i64,
    text: String,
}

impl CanonicalInstant {
    /// Unix milliseconds.
    pub fn unix_ms(&self) -> i64 {
        self.unix_ms
    }

    /// UTC with exactly three fraction digits, `2026-12-08T09:00:00.000Z`.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// `text` as an instant, when it is strict RFC 3339 `YYYY-MM-DDTHH:MM:SS[.f{1,3}](Z|±HH:MM)`
/// naming a real instant whose UTC year has four digits. No rounding happens anywhere: a fourth
/// fraction digit, 24:00, 30 February or a leap second is `None`, so a time a caller wrote is
/// either read exactly or refused.
pub fn canonical_instant(text: &str) -> Option<CanonicalInstant> {
    if !shaped(text) {
        return None;
    }
    let at = OffsetDateTime::parse(text, &Rfc3339)
        .ok()?
        .checked_to_offset(UtcOffset::UTC)?;
    if !(0..=9999).contains(&at.year()) {
        return None;
    }
    let unix_ms = i64::try_from(at.unix_timestamp_nanos().div_euclid(1_000_000)).ok()?;
    let text = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond()
    );
    Some(CanonicalInstant { unix_ms, text })
}

/// `YYYY-MM-DDTHH:MM:SS`, at most three fraction digits, then `Z` or `±HH:MM`, and no leap
/// second. Whether the date exists is the parser's call.
fn shaped(text: &str) -> bool {
    let b = text.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|p| p.iter().all(u8::is_ascii_digit));
    let date_time = digits(0..4)
        && b.get(4) == Some(&b'-')
        && digits(5..7)
        && b.get(7) == Some(&b'-')
        && digits(8..10)
        && b.get(10) == Some(&b'T')
        && digits(11..13)
        && b.get(13) == Some(&b':')
        && digits(14..16)
        && b.get(16) == Some(&b':')
        && digits(17..19)
        && b.get(17..19) != Some(b"60");
    if !date_time {
        return false;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let end = fraction
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(fraction.len());
        if !(1..=3).contains(&end) {
            return false;
        }
        rest = &fraction[end..];
    }
    match rest.as_bytes() {
        [b'Z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => [h1, h2, m1, m2].iter().all(|d| d.is_ascii_digit()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_strict_time_reads_exactly_and_answers_in_the_audit_form() {
        for (written, text, unix_ms) in [
            (
                "2026-10-19T00:00:00+09:00",
                "2026-10-18T15:00:00.000Z",
                1_792_335_600_000,
            ),
            (
                "2026-10-18T15:00:00.5Z",
                "2026-10-18T15:00:00.500Z",
                1_792_335_600_500,
            ),
            (
                "2026-10-18T15:00:00.123Z",
                "2026-10-18T15:00:00.123Z",
                1_792_335_600_123,
            ),
            (
                "2026-10-19T00:30:00.999+09:30",
                "2026-10-18T15:00:00.999Z",
                1_792_335_600_999,
            ),
            (
                "2026-10-19T06:00:00+15:00",
                "2026-10-18T15:00:00.000Z",
                1_792_335_600_000,
            ),
        ] {
            let instant = canonical_instant(written).unwrap_or_else(|| panic!("{written}"));
            assert_eq!(instant.as_str(), text, "{written}");
            assert_eq!(instant.unix_ms(), unix_ms, "{written}");
            assert_eq!(
                canonical_instant(text),
                Some(instant),
                "the answer reads back as itself"
            );
        }
    }

    #[test]
    fn a_time_that_would_need_rounding_or_normalizing_is_refused() {
        for written in [
            "2026-10-18T15:00:00.0005Z",
            "2026-10-19T00:00:00.0009+09:00",
            "2026-10-18T15:00:00.1234567890Z",
            "2026-10-19T24:00:00+09:00",
            "2026-02-30T00:00:00Z",
            "2026-10-19T23:59:60Z",
            "2026-10-18t15:00:00z",
            "2026-10-18T15:00:00",
            " 2026-10-18T15:00:00Z",
            "2026-10-18T15:00:00Z ",
            "2026-10-18T15:00:00.Z",
            "0000-01-01T00:00:00+09:00",
            "9999-12-31T23:00:00-09:00",
            "2026-10-18",
            "now",
        ] {
            assert_eq!(canonical_instant(written), None, "{written:?}");
        }
    }
}
