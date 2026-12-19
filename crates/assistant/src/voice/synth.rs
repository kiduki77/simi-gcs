//! Read-aloud with a Korean voice installed on this PC: WinRT `SpeechSynthesizer`, whose voices
//! are the installed OneCore voices. Never a network voice, and never SSML.

use std::sync::mpsc::SyncSender;

use super::{SynthesisError, SynthesisJob, Synthesizer};

/// The ko-KR voice installed on this PC. Answers `Unsupported` on a build that is not Windows.
pub struct LocalVoice;

#[cfg(not(windows))]
impl Synthesizer for LocalVoice {
    fn start(
        &self,
        _: &str,
        _: SyncSender<Result<Vec<u8>, SynthesisError>>,
    ) -> Result<SynthesisJob, SynthesisError> {
        Err(SynthesisError::Unsupported)
    }
}

#[cfg(windows)]
mod winrt {
    use std::sync::mpsc::SyncSender;

    use windows::Media::SpeechSynthesis::{
        SpeechSynthesisStream, SpeechSynthesizer, VoiceInformation,
    };
    use windows::Storage::Streams::{Buffer, DataReader, InputStreamOptions};
    use windows::core::HSTRING;

    use super::super::{SynthesisError, SynthesisJob};

    fn failed(error: &windows::core::Error) -> SynthesisError {
        SynthesisError::Failed(format!("{:#010x}", error.code().0))
    }

    fn korean_voice() -> Result<VoiceInformation, SynthesisError> {
        let voices = SpeechSynthesizer::AllVoices().map_err(|error| failed(&error))?;
        let count = voices.Size().map_err(|error| failed(&error))?;
        (0..count)
            .filter_map(|at| voices.GetAt(at).ok())
            .find(|voice| voice.Language().is_ok_and(|language| language == "ko-KR"))
            .ok_or(SynthesisError::NoKoreanVoice)
    }

    fn wav_bytes(stream: &SpeechSynthesisStream) -> windows::core::Result<Vec<u8>> {
        let size = u32::try_from(stream.Size()?).map_err(|_| windows::core::Error::empty())?;
        let read = stream
            .ReadAsync(&Buffer::Create(size)?, size, InputStreamOptions::None)?
            .join()?;
        let mut bytes = vec![0; usize::try_from(read.Length()?).unwrap_or(0)];
        DataReader::FromBuffer(&read)?.ReadBytes(&mut bytes)?;
        Ok(bytes)
    }

    pub(super) fn start(
        text: &str,
        done: SyncSender<Result<Vec<u8>, SynthesisError>>,
    ) -> Result<SynthesisJob, SynthesisError> {
        let voice = korean_voice()?;
        let synthesizer = SpeechSynthesizer::new().map_err(|error| failed(&error))?;
        synthesizer
            .SetVoice(&voice)
            .map_err(|error| failed(&error))?;
        let operation = synthesizer
            .SynthesizeTextToStreamAsync(&HSTRING::from(text))
            .map_err(|error| failed(&error))?;
        operation
            .when(move |stream| {
                let result = stream.and_then(|stream| wav_bytes(&stream));
                drop(synthesizer);
                let _ = done.send(result.map_err(|error| failed(&error)));
            })
            .map_err(|error| failed(&error))?;
        Ok(SynthesisJob::new(move || {
            let _ = operation.Cancel();
        }))
    }
}

#[cfg(windows)]
impl Synthesizer for LocalVoice {
    fn start(
        &self,
        text: &str,
        done: SyncSender<Result<Vec<u8>, SynthesisError>>,
    ) -> Result<SynthesisJob, SynthesisError> {
        winrt::start(text, done)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::mpsc::sync_channel;
    use std::time::{Duration, Instant};

    use super::LocalVoice;
    use crate::voice::Synthesizer;

    #[test]
    #[ignore = "needs a ko-KR voice installed on this PC"]
    fn winrt_speaks_korean() {
        let sentence = "230번 기체가 착륙했습니다. 배터리는 45퍼센트입니다. ";
        let text: String = sentence.chars().cycle().take(500).collect();
        let (done, finished) = sync_channel(1);
        let started = Instant::now();
        let _job = LocalVoice.start(&text, done).expect("synthesis starts");
        let wav = finished
            .recv_timeout(Duration::from_secs(60))
            .expect("synthesis finishes")
            .expect("synthesis succeeds");
        println!("500 chars: {} bytes in {:?}", wav.len(), started.elapsed());
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
    }
}
