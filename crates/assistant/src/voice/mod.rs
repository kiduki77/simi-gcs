//! Speech on this PC: a short WAV becomes Korean text, and answer text becomes a WAV spoken by a
//! Korean voice installed here. No third-party or internet service receives the audio or text.
//!
//! Each route has one worker thread that owns its engine and takes jobs from a channel. At most
//! one job runs and one waits per route; a third request is refused at the door. A job whose
//! client went away is skipped. Nothing here logs the audio, the transcript or the text.

mod filter;
mod mel;
mod synth;
mod tokens;
mod wav;
mod whisper;

#[cfg(test)]
mod acceptance;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use unicode_normalization::UnicodeNormalization;
use utoipa::ToSchema;

pub use synth::LocalVoice;
pub use wav::WavRejection;
pub use whisper::SpeechModel;

use crate::AssistantError;

/// The model counts as present only when all three are files.
const MODEL_FILES: [&str; 3] = ["model.bin", "config.json", "vocabulary.txt"];
/// One running and one waiting: a person waits for the answer, and a deeper queue only delays it.
const MAX_ADMITTED: usize = 2;
/// About 100 s of speech; the client sends long answers in sentence groups.
const MAX_TEXT_CHARS: usize = 500;
/// The largest transcribe body read; a larger one is refused unread.
pub(crate) const MAX_WAV_BYTES: usize = wav::MAX_WAV_BYTES;
/// A synthesis that has not finished after this long is cancelled. A guess: OneCore speaks far
/// faster than real time, and a waiting operator still gets an answer.
pub const SYNTH_DEADLINE: Duration = Duration::from_secs(20);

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

/// Why a synthesize text is refused before any voice runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextRejection {
    Empty,
    TooLong,
    /// A C0 or C1 control character other than a newline.
    ControlChar,
}

impl TextRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            TextRejection::Empty => "empty",
            TextRejection::TooLong => "too_long",
            TextRejection::ControlChar => "control_char",
        }
    }
}

/// Why no local Korean voice can speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceMissing {
    NoKoreanVoice,
    UnsupportedPlatform,
    /// The server started without speech.
    NotConnected,
}

impl VoiceMissing {
    pub fn as_str(self) -> &'static str {
        match self {
            VoiceMissing::NoKoreanVoice => "no_korean_voice",
            VoiceMissing::UnsupportedPlatform => "unsupported_platform",
            VoiceMissing::NotConnected => "not_connected",
        }
    }
}

/// What a recording said.
#[derive(Debug, Serialize, ToSchema)]
pub struct Transcript {
    /// Empty when no speech was heard.
    pub text: String,
    /// The length of the recording, to the millisecond.
    pub audio_seconds: f64,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SynthesizeRequest {
    /// Plain text, at most 500 characters. Newlines are kept; other control characters are
    /// refused.
    pub text: String,
}

/// A place in a route's queue, given back when its job is done or skipped.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Job<I, O> {
    input: I,
    reply: oneshot::Sender<O>,
    slot: Slot,
}

/// One route's door and the channel to its worker.
struct Route<I, O> {
    jobs: Sender<Job<I, O>>,
    admitted: Arc<AtomicUsize>,
}

impl<I, O> Route<I, O> {
    /// Spawns the worker. `make` runs on the worker thread first and gives the function the
    /// worker calls for each job whose client is still waiting.
    fn spawn<W>(name: &str, make: impl FnOnce() -> W + Send + 'static) -> Route<I, O>
    where
        I: Send + 'static,
        O: Send + 'static,
        W: FnMut(I) -> O,
    {
        let (jobs, queue): (_, Receiver<Job<I, O>>) = mpsc::channel();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let mut work = make();
                for Job { input, reply, slot } in queue {
                    if reply.is_closed() {
                        continue;
                    }
                    let output = work(input);
                    drop(slot);
                    let _ = reply.send(output);
                }
            })
            .expect("the speech worker starts");
        Route {
            jobs,
            admitted: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Queues `input`, or `None` when one job runs and one waits already.
    fn submit(&self, input: I) -> Option<oneshot::Receiver<O>> {
        self.admitted
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count < MAX_ADMITTED).then_some(count + 1)
            })
            .ok()?;
        let slot = Slot(Arc::clone(&self.admitted));
        let (reply, answer) = oneshot::channel();
        // The worker lives as long as the route, so the send cannot fail.
        let _ = self.jobs.send(Job { input, reply, slot });
        Some(answer)
    }
}

type Transcription = Result<DecodedSpeech, ()>;
type Speech = Result<Vec<u8>, SynthesisError>;

/// The transcription and synthesis workers, one per route.
#[derive(Clone)]
pub struct Voice {
    inner: Arc<Workers>,
}

struct Workers {
    model_dir: PathBuf,
    transcriber: Route<Vec<f32>, Transcription>,
    speaker: Route<String, Speech>,
}

fn model_present(model_dir: &Path) -> bool {
    MODEL_FILES
        .iter()
        .all(|name| model_dir.join(name).is_file())
}

/// The transcription worker's engine: the model once it loaded, and the loader for retries.
struct Transcriber<L> {
    model_dir: PathBuf,
    load: L,
    model: Option<Box<dyn Decoder>>,
}

impl<L> Transcriber<L>
where
    L: FnMut(&Path) -> Result<Box<dyn Decoder>, String>,
{
    /// The loaded model, loading it first if needed. A failed load is tried again next time.
    fn model(&mut self) -> Option<&mut Box<dyn Decoder>> {
        if self.model.is_none() {
            let (load, dir) = (&mut self.load, &self.model_dir);
            match catch_unwind(AssertUnwindSafe(|| load(dir))) {
                Ok(Ok(decoder)) => self.model = Some(decoder),
                Ok(Err(error)) => tracing::warn!(%error, "the speech model did not load"),
                Err(_) => tracing::warn!("the speech model loader panicked"),
            }
        }
        self.model.as_mut()
    }

    /// A decoder that fails or panics fails only this job; the worker lives on.
    fn decode(&mut self, samples: &[f32]) -> Transcription {
        let decoder = self.model().ok_or(())?;
        match catch_unwind(AssertUnwindSafe(|| decoder.decode(samples))) {
            Ok(Ok(decoded)) => Ok(decoded),
            Ok(Err(error)) => {
                tracing::warn!(%error, "the speech model failed");
                Err(())
            }
            Err(_) => {
                tracing::warn!("the speech model panicked");
                Err(())
            }
        }
    }
}

/// Starts a synthesis and waits for it until `deadline`; a synthesis still running then is
/// cancelled and its late result dropped.
fn speak(synthesizer: &dyn Synthesizer, text: &str, deadline: Duration) -> Speech {
    let (done, finished) = mpsc::sync_channel(1);
    let job = catch_unwind(AssertUnwindSafe(|| synthesizer.start(text, done)))
        .unwrap_or_else(|_| Err(SynthesisError::Failed("the voice panicked".to_owned())))?;
    match finished.recv_timeout(deadline) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            job.cancel();
            Err(SynthesisError::Failed("past the deadline".to_owned()))
        }
        Err(RecvTimeoutError::Disconnected) => Err(SynthesisError::Failed(
            "the voice ended without a result".to_owned(),
        )),
    }
}

impl Voice {
    /// Starts both workers. `loader` runs on the transcription worker: at start when the model
    /// files are present, else on first use, and again after a failed load.
    pub fn open<L>(config: VoiceConfig, loader: L, synthesizer: Arc<dyn Synthesizer>) -> Voice
    where
        L: FnMut(&Path) -> Result<Box<dyn Decoder>, String> + Send + 'static,
    {
        let VoiceConfig {
            model_dir,
            synth_deadline,
        } = config;
        // Decided here, not on the worker, so files placed after start wait for first use.
        let preload = model_present(&model_dir);
        let mut transcriber = Transcriber {
            model_dir: model_dir.clone(),
            load: loader,
            model: None,
        };
        let transcriber = Route::spawn("speech-transcribe", move || {
            if preload {
                transcriber.model();
            }
            move |samples: Vec<f32>| transcriber.decode(&samples)
        });
        let speaker = Route::spawn("speech-synthesize", move || {
            move |text: String| speak(synthesizer.as_ref(), &text, synth_deadline)
        });
        Voice {
            inner: Arc::new(Workers {
                model_dir,
                transcriber,
                speaker,
            }),
        }
    }
}

fn round_to_ms(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

/// A recording to text. Silence answers empty text without the model; the rest goes to the
/// transcription worker.
pub(crate) async fn transcribe(
    voice: Option<&Voice>,
    wav: &[u8],
) -> Result<Transcript, AssistantError> {
    let samples = wav::samples(wav).map_err(|error| match error {
        wav::WavError::Invalid(reason) => AssistantError::SpeechAudioInvalid(reason),
        wav::WavError::TooLong => AssistantError::SpeechAudioTooLarge,
    })?;
    let audio_seconds = round_to_ms(samples.len() as f64 / f64::from(wav::SAMPLE_RATE));
    if !filter::has_speech(&samples) {
        return Ok(Transcript {
            text: String::new(),
            audio_seconds,
        });
    }
    let voice = voice.ok_or(AssistantError::SpeechModelMissing)?;
    if !model_present(&voice.inner.model_dir) {
        return Err(AssistantError::SpeechModelMissing);
    }
    let answer = voice
        .inner
        .transcriber
        .submit(samples)
        .ok_or(AssistantError::SpeechBusy)?;
    let decoded = answer
        .await
        .map_err(|_| AssistantError::SpeechModelFailed)?
        .map_err(|()| AssistantError::SpeechModelFailed)?;
    Ok(Transcript {
        text: filter::accepted_text(&decoded),
        audio_seconds,
    })
}

/// The text NFC-normalized, after the checks that refuse it.
fn speakable(text: &str) -> Result<String, TextRejection> {
    let text: String = text.nfc().collect();
    if text.trim().is_empty() {
        return Err(TextRejection::Empty);
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(TextRejection::TooLong);
    }
    if text.chars().any(|c| c.is_control() && c != '\n') {
        return Err(TextRejection::ControlChar);
    }
    Ok(text)
}

/// Text to WAV bytes spoken by the local Korean voice.
pub(crate) async fn synthesize(
    voice: Option<&Voice>,
    text: &str,
) -> Result<Vec<u8>, AssistantError> {
    let text = speakable(text).map_err(AssistantError::SpeechTextInvalid)?;
    let voice = voice.ok_or(AssistantError::SpeechVoiceMissing(
        VoiceMissing::NotConnected,
    ))?;
    let answer = voice
        .inner
        .speaker
        .submit(text)
        .ok_or(AssistantError::SpeechBusy)?;
    match answer.await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(SynthesisError::NoKoreanVoice)) => Err(AssistantError::SpeechVoiceMissing(
            VoiceMissing::NoKoreanVoice,
        )),
        Ok(Err(SynthesisError::Unsupported)) => Err(AssistantError::SpeechVoiceMissing(
            VoiceMissing::UnsupportedPlatform,
        )),
        Ok(Err(SynthesisError::Failed(error))) => {
            tracing::warn!(%error, "the local voice failed");
            Err(AssistantError::SpeechSynthesisFailed)
        }
        Err(_) => Err(AssistantError::SpeechSynthesisFailed),
    }
}

#[cfg(test)]
mod tests {
    use super::{TextRejection, round_to_ms, speakable};

    #[test]
    fn text_checks_name_the_reason() {
        assert_eq!(speakable(""), Err(TextRejection::Empty));
        assert_eq!(speakable(" \n\u{3000}"), Err(TextRejection::Empty));
        assert_eq!(speakable(&"가".repeat(501)), Err(TextRejection::TooLong));
        assert_eq!(speakable(&"가".repeat(500)), Ok("가".repeat(500)));
        assert_eq!(speakable("탭\t문자"), Err(TextRejection::ControlChar));
        assert_eq!(speakable("C1\u{85}문자"), Err(TextRejection::ControlChar));
        assert_eq!(speakable("첫 줄\n둘째 줄"), Ok("첫 줄\n둘째 줄".to_owned()));
    }

    #[test]
    fn audio_seconds_round_to_the_millisecond() {
        assert!((round_to_ms(16_001.0 / 16_000.0) - 1.0).abs() < f64::EPSILON);
        assert!((round_to_ms(16_008.0 / 16_000.0) - 1.001).abs() < f64::EPSILON);
    }
}
