//! Speech on this PC: a short WAV becomes Korean text, and answer text becomes a WAV spoken by a
//! Korean voice installed here. No audio or text leaves the PC.

mod filter;
mod mel;
mod tokens;
mod wav;
mod whisper;

#[cfg(test)]
mod acceptance;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::Duration;

pub use whisper::SpeechModel;

/// Where the model lives and how long a synthesis may run.
#[derive(Debug, Clone)]
pub struct VoiceConfig {
    /// Holds `model.bin`, `config.json` and `vocabulary.txt`.
    pub model_dir: PathBuf,
    /// A synthesis still running after this long is cancelled and answers 503.
    pub synth_deadline: Duration,
}

/// What the model heard in one recording, before the silence and sign-off filters.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedSpeech {
    pub text: String,
    pub no_speech_prob: f32,
    /// The average log-probability of the decoded tokens.
    pub avg_logprob: f32,
}

/// A loaded speech model. Lives on the transcription worker thread.
pub trait Decoder: Send {
    /// `samples` are 16 kHz mono in `[-1, 1)`, at most 30 s.
    fn decode(&mut self, samples: &[f32]) -> Result<DecodedSpeech, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynthesisError {
    /// No ko-KR voice is installed on this PC.
    NoKoreanVoice,
    /// This build has no local voice engine.
    Unsupported,
    Failed(String),
}

/// A synthesis in progress. Cancelling it lets its slot go to the next request.
pub struct SynthesisJob {
    cancel: Box<dyn FnOnce() + Send>,
}

impl SynthesisJob {
    pub fn new(cancel: impl FnOnce() + Send + 'static) -> SynthesisJob {
        SynthesisJob {
            cancel: Box::new(cancel),
        }
    }

    pub fn cancel(self) {
        (self.cancel)();
    }
}

/// Speaks text with a voice installed on this PC.
pub trait Synthesizer: Send + Sync {
    /// Starts speaking `text` (plain text, never markup). The WAV bytes, or the failure, arrive
    /// on `done`.
    fn start(
        &self,
        text: &str,
        done: SyncSender<Result<Vec<u8>, SynthesisError>>,
    ) -> Result<SynthesisJob, SynthesisError>;
}

/// The transcription and synthesis workers, one per route.
#[derive(Clone)]
pub struct Voice {}

impl Voice {
    /// Starts both workers. `loader` runs on the transcription worker: at start when the model
    /// files are present, else on first use, and again after a failed load.
    pub fn open<L>(config: VoiceConfig, loader: L, synthesizer: Arc<dyn Synthesizer>) -> Voice
    where
        L: FnMut(&Path) -> Result<Box<dyn Decoder>, String> + Send + 'static,
    {
        let _ = (config, loader, synthesizer);
        todo!("G7-05: start the transcription and synthesis workers")
    }
}
