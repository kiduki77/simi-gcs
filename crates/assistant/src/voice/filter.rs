//! The old GCS's silence gate, hallucination filters and trailing punctuation strip.

use std::sync::LazyLock;

use regex::Regex;

use super::DecodedSpeech;
use super::wav::SAMPLE_RATE;

/// 20 ms frames.
const FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 50;
const SPEECH_FLOOR_DBFS: f64 = -45.0;
/// 0.1 s of loud frames. A one-syllable answer ("네") lasts about 0.22 s (old SAPI measurement).
const MIN_LOUD_FRAMES: usize = SAMPLE_RATE as usize / 10 / FRAME_SAMPLES;
const NO_SPEECH_PROB: f32 = 0.6;
const LOW_LOGPROB: f32 = -1.0;
/// What Whisper makes up for quiet audio. Dropped only when the whole text, without spaces and
/// punctuation, is one of these.
const SILENCE_HALLUCINATIONS: [&str; 5] = [
    "감사합니다",
    "시청해주셔서감사합니다",
    "구독과좋아요부탁드립니다",
    "구독과좋아요알림설정부탁드립니다",
    "이영상이도움이되었습니다",
];

static SPACE_OR_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Z}\p{P}]").expect("a valid pattern"));
/// News sign-offs change only the reporter's name (old measurement: 이다솔, 김수근, 지은혜).
static NEWS_SIGN_OFF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:MBC|KBS|SBS|YTN)뉴스\w{2,4}입니다$").expect("a valid pattern")
});

/// Whether at least 0.1 s of 20 ms frames are louder than -45 dBFS. Quieter audio never reaches
/// the model, which makes things up for it.
pub(crate) fn has_speech(samples: &[f32]) -> bool {
    let loud = samples
        .as_chunks::<FRAME_SAMPLES>()
        .0
        .iter()
        .filter(|frame| {
            let energy: f64 = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let rms = (energy / FRAME_SAMPLES as f64).sqrt();
            20.0 * rms.log10() > SPEECH_FLOOR_DBFS
        })
        .count();
    loud >= MIN_LOUD_FRAMES
}

/// The text the operator gets for what the model decoded; empty when nothing was said.
///
/// Trailing `.?!` and their full-width forms go, since a question mark would route a spoken
/// vehicle command past the fast-path refusal.
pub(crate) fn accepted_text(decoded: &DecodedSpeech) -> String {
    if decoded.no_speech_prob > NO_SPEECH_PROB && decoded.avg_logprob < LOW_LOGPROB {
        return String::new();
    }
    let squeezed = SPACE_OR_PUNCTUATION.replace_all(&decoded.text, "");
    if SILENCE_HALLUCINATIONS.contains(&squeezed.as_ref()) || NEWS_SIGN_OFF.is_match(&squeezed) {
        return String::new();
    }
    decoded
        .text
        .trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '.' | '?' | '!' | '。' | '．' | '？' | '！')
        })
        .trim_start()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{FRAME_SAMPLES, has_speech};

    fn tone(seconds: f64, amplitude: f64) -> Vec<f32> {
        let count = (seconds * 16_000.0).round() as usize;
        (0..count)
            .map(|i| (std::f64::consts::TAU * 440.0 * i as f64 / 16_000.0).sin() * amplitude)
            .map(|value| value as f32)
            .collect()
    }

    fn noise(seconds: f64, amplitude: f32) -> Vec<f32> {
        let count = (seconds * 16_000.0).round() as usize;
        let mut state = 1772_u32;
        (0..count)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (f32::from(u16::try_from(state >> 16).unwrap()) / 32_768.0 - 1.0) * amplitude
            })
            .collect()
    }

    #[test]
    fn silence_and_quiet_noise_are_not_speech() {
        assert!(!has_speech(&vec![0.0; 32_000]));
        // Uniform noise of amplitude a has an RMS of a / sqrt(3); -50 dBFS RMS.
        let amplitude = 10_f32.powf(-50.0 / 20.0) * 3_f32.sqrt();
        assert!(!has_speech(&noise(2.0, amplitude)));
        assert!(!has_speech(&vec![0.5; FRAME_SAMPLES - 1]));
    }

    #[test]
    fn one_short_syllable_in_silence_is_speech() {
        // A sine of RMS -20 dBFS has a peak of 0.1 * sqrt(2).
        let mut samples = vec![0.0; 16_000];
        samples.extend(tone(0.22, 0.1 * 2_f64.sqrt()));
        samples.extend(vec![0.0; 16_000]);
        assert!(has_speech(&samples));
        assert!(!has_speech(&tone(0.08, 0.1 * 2_f64.sqrt())));
    }
}
