//! G7-05 frozen acceptance tests for the pure parts of speech: WAV checks, the old GCS's
//! filters, and the decoder's inputs pinned to the old Python by `speech_mel.json`.

use serde_json::Value;

use super::DecodedSpeech;
use super::filter::accepted_text;
use super::mel::{FRAMES, log_mel};
use super::tokens::token_text;
use super::wav::{WavError, WavRejection, samples};
use super::whisper::options;

const PCM: u16 = 1;
const FLOAT: u16 = 3;

fn chunk(id: &[u8; 4], declared: u32, body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&declared.to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn fmt(format: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
    let block = channels * bits / 8;
    let mut body = Vec::new();
    body.extend_from_slice(&format.to_le_bytes());
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&rate.to_le_bytes());
    body.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
    body.extend_from_slice(&block.to_le_bytes());
    body.extend_from_slice(&bits.to_le_bytes());
    chunk(b"fmt ", 16, &body)
}

fn riff(form: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = form.iter().copied().chain(chunks.concat()).collect();
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn wav(format: u16, channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
    let declared = u32::try_from(data.len()).unwrap();
    riff(
        b"WAVE",
        &[
            fmt(format, channels, rate, bits),
            chunk(b"data", declared, data),
        ],
    )
}

fn tone_bytes(samples: usize) -> Vec<u8> {
    (0..samples)
        .flat_map(|i| {
            let phase =
                std::f64::consts::TAU * 440.0 * f64::from(u32::try_from(i).unwrap()) / 16_000.0;
            let value = (phase.sin() * 3000.0) as i16;
            value.to_le_bytes()
        })
        .collect()
}

#[test]
fn wav_rejections_name_the_reason() {
    use WavRejection::{Empty, Not16khz, NotMono, NotPcm16, NotWav};
    let speech = tone_bytes(1600);
    let no_data = riff(b"WAVE", &[fmt(PCM, 1, 16_000, 16)]);
    let not_wave = riff(
        b"AVI ",
        &[fmt(PCM, 1, 16_000, 16), chunk(b"data", 4, &[0; 4])],
    );
    let huge_fmt = riff(b"WAVE", &[chunk(b"fmt ", 0xFFFF_FFF0, &[1, 0, 1, 0])]);
    let huge_empty_data = riff(
        b"WAVE",
        &[fmt(PCM, 1, 16_000, 16), chunk(b"data", 0xFFFF_FFFF, &[])],
    );
    let cases: Vec<(&str, Vec<u8>, WavRejection)> = vec![
        ("an empty body", Vec::new(), NotWav),
        ("text", b"this is not a wav file at all".to_vec(), NotWav),
        ("a RIFF that is not WAVE", not_wave, NotWav),
        ("a WAVE with no data chunk", no_data, NotWav),
        ("a fmt chunk larger than the body", huge_fmt, NotWav),
        ("8-bit", wav(PCM, 1, 16_000, 8, &speech), NotPcm16),
        ("32-bit float", wav(FLOAT, 1, 16_000, 32, &speech), NotPcm16),
        (
            "8-bit stereo 44.1 kHz",
            wav(PCM, 2, 44_100, 8, &speech),
            NotPcm16,
        ),
        ("stereo 44.1 kHz", wav(PCM, 2, 44_100, 16, &speech), NotMono),
        ("stereo", wav(PCM, 2, 16_000, 16, &speech), NotMono),
        ("44.1 kHz", wav(PCM, 1, 44_100, 16, &speech), Not16khz),
        (
            "44.1 kHz with no samples",
            wav(PCM, 1, 44_100, 16, &[]),
            Not16khz,
        ),
        ("no samples", wav(PCM, 1, 16_000, 16, &[]), Empty),
        (
            "a 1-byte data chunk",
            wav(PCM, 1, 16_000, 16, &[0x7F]),
            Empty,
        ),
        (
            "a data size of 0xFFFFFFFF and no bytes",
            huge_empty_data,
            Empty,
        ),
    ];
    for (name, body, reason) in cases {
        assert_eq!(
            samples(&body),
            Err(WavError::Invalid(reason)),
            "{name} is refused as {reason:?}"
        );
    }

    let data: Vec<u8> = [16_384_i16, -32_768, 0, 32_767]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    assert_eq!(
        samples(&wav(PCM, 1, 16_000, 16, &data)),
        Ok(vec![0.5, -1.0, 0.0, 32_767.0 / 32_768.0]),
        "a valid WAV gives its samples scaled by 1/32768"
    );
}

fn decoded(text: &str, no_speech_prob: f32, avg_logprob: f32) -> DecodedSpeech {
    DecodedSpeech {
        text: text.to_owned(),
        no_speech_prob,
        avg_logprob,
    }
}

#[test]
fn no_speech_needs_both_conditions() {
    let text = "기체 목록 보여줘";
    assert_eq!(accepted_text(&decoded(text, 0.7, -1.2)), "");
    assert_eq!(accepted_text(&decoded(text, 0.7, -0.5)), text);
    assert_eq!(accepted_text(&decoded(text, 0.5, -2.0)), text);
    assert_eq!(
        accepted_text(&decoded(text, 0.6, -1.2)),
        text,
        "no_speech_prob must be above 0.6"
    );
    assert_eq!(
        accepted_text(&decoded(text, 0.7, -1.0)),
        text,
        "avg_logprob must be below -1.0"
    );
}

#[test]
fn known_sign_offs_are_dropped_only_whole() {
    for sign_off in [
        "시청해 주셔서 감사합니다.",
        "MBC 뉴스 이다솔입니다",
        "감사합니다",
        "구독과 좋아요 부탁드립니다!",
        "구독과 좋아요, 알림 설정 부탁드립니다.",
        "이 영상이 도움이 되었습니다.",
        "KBS 뉴스 김수근입니다.",
        "YTN 뉴스 지은혜입니다",
        "SBS 뉴스 홍길동입니다",
    ] {
        assert_eq!(
            accepted_text(&decoded(sign_off, 0.1, -0.2)),
            "",
            "{sign_off} is dropped"
        );
    }
    for kept in ["감사합니다 230번 상태", "MBC 뉴스 이다솔입니다 230번 이륙"] {
        assert_eq!(
            accepted_text(&decoded(kept, 0.1, -0.2)),
            kept,
            "{kept} is kept as is"
        );
    }
}

fn fixture() -> Value {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/assistant/speech_mel.json"
    ))
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn cases<'a>(fixture: &'a Value, kind: &str) -> Vec<&'a Value> {
    let cases: Vec<&Value> = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["kind"] == kind)
        .collect();
    assert!(!cases.is_empty(), "the fixture has {kind} cases");
    cases
}

fn index(value: &Value) -> usize {
    usize::try_from(value.as_u64().unwrap()).unwrap()
}

#[test]
fn log_mel_matches_the_old_gcs() {
    let fixture = fixture();
    let tolerance = fixture["tolerance"]["log_mel_abs"].as_f64().unwrap();
    for case in cases(&fixture, "log_mel") {
        let name = format!("{} ({} mels)", case["name"], case["n_mels"]);
        let n_mels = index(&case["n_mels"]);
        let input: Vec<f32> = case["samples_i16"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| f32::from(i16::try_from(value.as_i64().unwrap()).unwrap()) / 32_768.0)
            .collect();
        let mel = log_mel(&input, n_mels);
        assert_eq!(mel.len(), n_mels * FRAMES, "{name}: [n_mels, 3000]");

        let mut worst = 0.0_f64;
        for (frame, column) in case["frames"]
            .as_array()
            .unwrap()
            .iter()
            .zip(case["values"].as_array().unwrap())
        {
            let frame = index(frame);
            for (m, expected) in column.as_array().unwrap().iter().enumerate() {
                let got = f64::from(mel[m * FRAMES + frame]);
                worst = worst.max((got - expected.as_f64().unwrap()).abs());
            }
        }
        assert!(
            worst <= tolerance,
            "{name}: max |rust - old| is {worst}, over {tolerance}"
        );

        let pad = mel[FRAMES - 1];
        assert!(
            (f64::from(pad) - case["pad_value"].as_f64().unwrap()).abs() <= tolerance,
            "{name}: pad value {pad} vs old {}",
            case["pad_value"]
        );
        for frame in index(&case["first_padded_frame"])..FRAMES {
            for m in 0..n_mels {
                assert_eq!(
                    mel[m * FRAMES + frame].to_bits(),
                    pad.to_bits(),
                    "{name}: every value of a padded frame equals the pad value (mel {m}, frame {frame})"
                );
            }
        }
    }
}

#[test]
fn token_text_matches_the_old_gcs() {
    let fixture = fixture();
    for case in cases(&fixture, "token_text") {
        let tokens: Vec<&str> = case["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|token| token.as_str().unwrap())
            .collect();
        assert_eq!(
            token_text(&tokens),
            case["text"].as_str().unwrap(),
            "{}",
            case["name"]
        );
    }
}

/// `ct2rs_sys::WhisperOptions` 0.12.0 as `{:?}` prints it: the library default (the old GCS's
/// ctranslate2 4.8.4 `generate` defaults) except beam 5, 224 tokens, scores and no_speech_prob.
const OLD_GCS_OPTIONS: &str = "WhisperOptions { beam_size: 5, patience: 1.0, length_penalty: 1.0, \
    repetition_penalty: 1.0, no_repeat_ngram_size: 0, max_length: 224, sampling_topk: 1, \
    sampling_temperature: 1.0, num_hypotheses: 1, return_scores: true, return_logits_vocab: false, \
    return_no_speech_prob: true, max_initial_timestamp_index: 50, suppress_blank: true, \
    suppress_tokens: [-1] }";

#[test]
fn decoder_options_match_the_old_gcs() {
    assert_eq!(
        format!("{:?}", options()),
        OLD_GCS_OPTIONS,
        "beam 5, 224 tokens, scores and no_speech_prob on, every other field the library default"
    );
}
