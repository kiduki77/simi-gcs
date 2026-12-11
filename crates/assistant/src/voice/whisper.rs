//! The Whisper-family CTranslate2 model under `var/speech-model/`, through `ct2rs-sys`.

use std::path::Path;

use super::{DecodedSpeech, Decoder};

/// The options passed to every `generate` call: a `ct2rs_sys::WhisperOptions` once the decoder
/// exists.
#[allow(dead_code, reason = "G7-05 scaffold; the decoder uses it")]
pub(crate) fn options() -> impl std::fmt::Debug {
    todo!("G7-05: decoder options")
}

/// The model loaded on the CPU with int8 weights.
pub struct SpeechModel {}

impl SpeechModel {
    pub fn load(model_dir: &Path) -> Result<SpeechModel, String> {
        let _ = model_dir;
        todo!("G7-05: load the CTranslate2 Whisper model")
    }
}

impl Decoder for SpeechModel {
    fn decode(&mut self, samples: &[f32]) -> Result<DecodedSpeech, String> {
        let _ = samples;
        todo!("G7-05: decode")
    }
}
