//! What a name the vehicle sends must be before the GCS names a file after it. The GCS archives on
//! Windows, where some names open a device, lose a trailing character, or are not files at all.

pub(crate) const MAX_COMPONENT_BYTES: usize = 255;

/// One path component the vehicle sent is a plain file or directory name on Windows and Linux alike.
pub(crate) fn is_portable_component(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= MAX_COMPONENT_BYTES
        // Windows drops a trailing dot or space, so `a.` would land on `a` and `.. ` on `..`.
        && !part.ends_with(['.', ' '])
        && !part.chars().any(is_forbidden)
        && !is_reserved_device_name(part)
        && !is_short_name_alias(part)
}

/// `PROGRA~1` may be the 8.3 alias Windows gave another file of the same directory, so writing it
/// would overwrite that file.
fn is_short_name_alias(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part);
    stem.rsplit_once('~')
        .is_some_and(|(_, number)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Control characters, Windows' reserved punctuation, and the bidi controls that make a name read as
/// another in the operator's file list.
fn is_forbidden(c: char) -> bool {
    matches!(
        c,
        '\0'..='\u{1f}'
            | '\u{7f}'
            | '<'
            | '>'
            | ':'
            | '"'
            | '/'
            | '\\'
            | '|'
            | '?'
            | '*'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// `nul.jsonl` opens the NUL device on Windows whatever the extension, so the stem before the first
/// dot decides, ASCII case-folded.
pub(crate) fn is_reserved_device_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    let numbered = |prefix: &str| {
        upper.strip_prefix(prefix).is_some_and(|rest| {
            let mut chars = rest.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        })
    };
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}
