//! The Whisper-family CTranslate2 model under `var/speech-model/`, through `ct2rs-sys`.

use std::path::Path;

use ct2rs_sys::{ComputeType, Config, Device, StorageView, Whisper, WhisperOptions};

use super::mel::{FRAMES, log_mel};
use super::tokens::token_text;
use super::{DecodedSpeech, Decoder};

/// Korean, transcription, no timestamps: the old GCS's prompt.
const PROMPT: [&str; 4] = [
    "<|startoftranscript|>",
    "<|ko|>",
    "<|transcribe|>",
    "<|notimestamps|>",
];

/// The options passed to every `generate` call. 224 tokens is the old `_MAX_TOKENS`.
pub(crate) fn options() -> WhisperOptions {
    WhisperOptions {
        beam_size: 5,
        max_length: 224,
        return_scores: true,
        return_no_speech_prob: true,
        ..WhisperOptions::default()
    }
}

/// Half the logical CPUs, at most 8: the old GCS measured 8 fastest and 12 slower.
fn threads() -> usize {
    let logical = std::thread::available_parallelism().map_or(2, std::num::NonZero::get);
    (logical / 2).clamp(1, 8)
}

/// The model loaded on the CPU with int8 weights.
pub struct SpeechModel {
    whisper: Whisper,
    n_mels: usize,
}

impl SpeechModel {
    pub fn load(model_dir: &Path) -> Result<SpeechModel, String> {
        let config = Config {
            device: Device::CPU,
            compute_type: ComputeType::INT8,
            num_threads_per_replica: threads(),
            ..Config::default()
        };
        let whisper = Whisper::new(model_dir, config).map_err(|error| error.to_string())?;
        let n_mels = whisper.n_mels();
        Ok(SpeechModel { whisper, n_mels })
    }
}

impl Decoder for SpeechModel {
    fn decode(&mut self, samples: &[f32]) -> Result<DecodedSpeech, String> {
        let mut features = log_mel(samples, self.n_mels);
        let features = StorageView::new(&[1, self.n_mels, FRAMES], &mut features, Device::CPU)
            .map_err(|error| error.to_string())?;
        let result = self
            .whisper
            .generate(&features, &[PROMPT.to_vec()], &options())
            .map_err(|error| error.to_string())?
            .into_iter()
            .next()
            .ok_or("the model gave no result")?;
        let tokens = result
            .sequences
            .first()
            .ok_or("the model gave no sequence")?;
        // With length_penalty 1 the score is the average log-probability of the tokens.
        let avg_logprob = *result.scores.first().ok_or("the model gave no score")?;
        Ok(DecodedSpeech {
            text: token_text(tokens),
            no_speech_prob: result.no_speech_prob,
            avg_logprob,
        })
    }
}
