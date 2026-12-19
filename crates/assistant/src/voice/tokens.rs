//! Byte-level BPE token strings to text, as the old GCS's `whisper_ct2_model.token_text`.

use std::sync::LazyLock;

/// GPT-2's byte-level BPE gives each byte a printable char; this maps them back.
static BYTE_OF_CHAR: LazyLock<Vec<(char, u8)>> = LazyLock::new(|| {
    let printable = |byte: u8| matches!(byte, b'!'..=b'~' | 0xA1..=0xAC | 0xAE..=0xFF);
    let mut table: Vec<(char, u8)> = (0..=255_u8)
        .filter(|&byte| printable(byte))
        .map(|byte| (char::from(byte), byte))
        .collect();
    table.extend(
        (0..=255_u8)
            .filter(|&byte| !printable(byte))
            .zip(256_u32..)
            .map(|(byte, code)| (char::from_u32(code).expect("below the surrogates"), byte)),
    );
    table.sort_unstable();
    table
});

/// `<|startoftranscript|>`, `<|ko|>` and the like.
fn is_special(token: &str) -> bool {
    token.len() >= 4 && token.starts_with("<|") && token.ends_with("|>") && !token.contains('\n')
}

pub(crate) fn token_text<S: AsRef<str>>(tokens: &[S]) -> String {
    let bytes: Vec<u8> = tokens
        .iter()
        .map(AsRef::as_ref)
        .filter(|token| !is_special(token))
        .flat_map(str::chars)
        .filter_map(|c| {
            BYTE_OF_CHAR
                .binary_search_by_key(&c, |&(key, _)| key)
                .ok()
                .map(|at| BYTE_OF_CHAR[at].1)
        })
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}
