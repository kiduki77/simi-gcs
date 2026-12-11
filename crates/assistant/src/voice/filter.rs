//! The old GCS's hallucination filters and trailing punctuation strip.

use super::DecodedSpeech;

/// The text the operator gets for what the model decoded; empty when nothing was said.
#[allow(dead_code, reason = "G7-05 scaffold; the worker uses it")]
pub(crate) fn accepted_text(decoded: &DecodedSpeech) -> String {
    let _ = decoded;
    todo!("G7-05: filter the decoded text")
}
