//! Python's `str.strip` and `str.isspace`.

/// `str.isspace`: Unicode `White_Space` plus the four information separators
/// U+001C..U+001F that Python also counts.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}
