//! The one form an instant takes on its way into a route and back out: the audit form,
//! `2026-12-08T09:00:00.000Z`. A route that reads a time and answers with it uses this, and so
//! does the assistant when it decides whether a leaf is a time the model chose.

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
    let _ = text;
    todo!("G7-02 rows C26, C27: the shared canonical instant")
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
