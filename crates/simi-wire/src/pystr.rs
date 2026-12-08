//! Python `str` rules the drone applies to text the GCS writes.

/// `str.isspace`: Unicode White_Space plus the four information separators U+001C to U+001F.
pub(crate) fn python_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}
