//! Byte-level BPE token strings to text, as the old GCS's `whisper_ct2_model.token_text`.

#[allow(dead_code, reason = "G7-05 scaffold; the decoder uses it")]
pub(crate) fn token_text<S: AsRef<str>>(tokens: &[S]) -> String {
    let _ = tokens;
    todo!("G7-05: token text")
}
