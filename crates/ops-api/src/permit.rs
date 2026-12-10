//! A flight approval number an operator types to pass a block that a real approval lifts: a route
//! through blocking airspace (spec appendix C-6), a mission above the altitude limit (C-9), or a
//! command altitude above it. Any operator may enter one. Admin is not required. Whoever uses it
//! records it in the audit with the actor and the vehicle (user decision 2026-12-09).

use std::fmt;

pub const MAX_NUMBER_CHARS: usize = 64;
pub const MAX_NOTE_CHARS: usize = 500;

/// A checked approval number and an optional note, both trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permit {
    number: String,
    note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermitError {
    /// `number` or `note`.
    pub field: &'static str,
    /// `empty`, `too_long` or `control_characters`. A note is never `empty`: a blank note is none.
    /// Format characters such as a right-to-left override or a zero-width space, line and
    /// paragraph separators, and Hangul fillers count as control characters. They hide in or
    /// reshape an audited number so it reads as something else.
    pub reason: &'static str,
}

impl fmt::Display for PermitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "permit {} {}", self.field, self.reason)
    }
}

impl std::error::Error for PermitError {}

impl Permit {
    pub fn new(number: &str, note: Option<&str>) -> Result<Permit, PermitError> {
        let number = checked("number", number, MAX_NUMBER_CHARS)?.ok_or(PermitError {
            field: "number",
            reason: "empty",
        })?;
        let note = match note {
            Some(note) => checked("note", note, MAX_NOTE_CHARS)?,
            None => None,
        };
        Ok(Permit { number, note })
    }

    pub fn number(&self) -> &str {
        &self.number
    }

    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }
}

/// `None` when blank.
fn checked(
    field: &'static str,
    text: &str,
    max_chars: usize,
) -> Result<Option<String>, PermitError> {
    let text = text.trim();
    let reason = if text.is_empty() {
        return Ok(None);
    } else if text.chars().count() > max_chars {
        "too_long"
    } else if text
        .chars()
        .any(|c| c.is_control() || is_format(c) || is_invisible(c))
    {
        "control_characters"
    } else {
        return Ok(Some(text.to_owned()));
    };
    Err(PermitError { field, reason })
}

/// Unicode general category Cf, as of Unicode 15.0.
fn is_format(c: char) -> bool {
    matches!(
        u32::from(c),
        0xAD | 0x600..=0x605
            | 0x61C
            | 0x6DD
            | 0x70F
            | 0x890..=0x891
            | 0x8E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Line and paragraph separators, which break a line like a control character, and the Hangul
/// fillers, letters that draw nothing.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{2028}' | '\u{2029}' | '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_is_trimmed_and_required() {
        let permit = Permit::new("  2026-서울-0142 ", Some("  ")).unwrap();
        assert_eq!(permit.number(), "2026-서울-0142");
        assert_eq!(permit.note(), None, "a blank note is no note");
        assert_eq!(
            Permit::new("   ", None),
            Err(PermitError {
                field: "number",
                reason: "empty"
            })
        );
    }

    #[test]
    fn long_or_control_text_is_refused() {
        let long = "1".repeat(MAX_NUMBER_CHARS + 1);
        assert_eq!(Permit::new(&long, None).unwrap_err().reason, "too_long");
        assert_eq!(
            Permit::new("12\n34", None).unwrap_err().reason,
            "control_characters"
        );
        for hidden in [
            "12\u{202E}43",
            "12\u{200B}34",
            "\u{FEFF}1234",
            "12\u{2028}34",
            "12\u{2029}34",
            "12\u{3164}34",
            "12\u{115F}34",
            "12\u{1160}34",
            "12\u{FFA0}34",
        ] {
            assert_eq!(
                Permit::new(hidden, None).unwrap_err().reason,
                "control_characters",
                "{hidden:?}"
            );
        }
        assert_eq!(
            Permit::new("1234", Some("협의\u{2066}완료")).unwrap_err(),
            PermitError {
                field: "note",
                reason: "control_characters"
            }
        );
        let note = "가".repeat(MAX_NOTE_CHARS + 1);
        assert_eq!(
            Permit::new("1234", Some(&note)).unwrap_err(),
            PermitError {
                field: "note",
                reason: "too_long"
            }
        );
        assert_eq!(
            Permit::new("1234", Some("관제 협의 완료")).unwrap().note(),
            Some("관제 협의 완료")
        );
    }
}
