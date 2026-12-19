//! WAV checks. Sample counts come from the bytes present, never from a header size field.

pub(crate) const SAMPLE_RATE: u32 = 16_000;
/// Whisper's single window, the old `MAX_AUDIO_SECONDS`.
pub(crate) const MAX_SAMPLES: usize = 30 * SAMPLE_RATE as usize;
/// A 30 s WAV with room for a header and a few extra chunks, the old `MAX_WAV_BYTES`.
pub(crate) const MAX_WAV_BYTES: usize = 44 + MAX_SAMPLES * 2 + 1024;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_PCM` after its leading format code.
const PCM_SUBFORMAT_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Why a body is not audio this route accepts, in the order the checks run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavRejection {
    NotWav,
    NotPcm16,
    NotMono,
    Not16khz,
    Empty,
}

impl WavRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            WavRejection::NotWav => "not_wav",
            WavRejection::NotPcm16 => "not_pcm16",
            WavRejection::NotMono => "not_mono",
            WavRejection::Not16khz => "not_16khz",
            WavRejection::Empty => "empty",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WavError {
    Invalid(WavRejection),
    /// More than 30 s of samples are present.
    TooLong,
}

struct Format {
    pcm: bool,
    channels: u16,
    rate: u32,
    bits: u16,
}

impl Format {
    fn parse(body: &[u8]) -> Option<Format> {
        let u16_at = |at: usize| Some(u16::from_le_bytes(body.get(at..at + 2)?.try_into().ok()?));
        let tag = u16_at(0)?;
        let channels = u16_at(2)?;
        let rate = u32::from_le_bytes(body.get(4..8)?.try_into().ok()?);
        let bits = u16_at(14)?;
        let pcm = match tag {
            WAVE_FORMAT_PCM => true,
            WAVE_FORMAT_EXTENSIBLE => body
                .get(24..40)
                .is_some_and(|guid| guid[..2] == [1, 0] && guid[2..] == PCM_SUBFORMAT_TAIL),
            _ => false,
        };
        Some(Format {
            pcm,
            channels,
            rate,
            bits,
        })
    }
}

/// The `fmt ` chunk and the bytes of the `data` chunk that are present. A `data` chunk ends the
/// walk: its declared size may run past the body (a streamed WAV says `0xFFFFFFFF`).
fn chunks(wav: &[u8]) -> Option<(Format, &[u8])> {
    if wav.get(..4)? != b"RIFF" || wav.get(8..12)? != b"WAVE" {
        return None;
    }
    let mut rest = &wav[12..];
    let mut format = None;
    loop {
        let id = rest.get(..4)?;
        let declared =
            usize::try_from(u32::from_le_bytes(rest.get(4..8)?.try_into().ok()?)).ok()?;
        let body = &rest[8..];
        if id == b"data" {
            return Some((format?, &body[..declared.min(body.len())]));
        }
        let content = body.get(..declared)?;
        if id == b"fmt " {
            format = Some(Format::parse(content)?);
        }
        rest = body.get(declared + (declared & 1)..)?;
    }
}

/// The samples of a 16 kHz mono PCM16 WAV, scaled to `[-1, 1)`.
pub(crate) fn samples(wav: &[u8]) -> Result<Vec<f32>, WavError> {
    let reject = |reason| Err(WavError::Invalid(reason));
    let Some((format, data)) = chunks(wav) else {
        return reject(WavRejection::NotWav);
    };
    if !format.pcm || format.bits != 16 {
        return reject(WavRejection::NotPcm16);
    }
    if format.channels != 1 {
        return reject(WavRejection::NotMono);
    }
    if format.rate != SAMPLE_RATE {
        return reject(WavRejection::Not16khz);
    }
    let count = data.len() / 2;
    if count == 0 {
        return reject(WavRejection::Empty);
    }
    if count > MAX_SAMPLES {
        return Err(WavError::TooLong);
    }
    Ok(data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| f32::from(i16::from_le_bytes(pair)) / 32_768.0)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{WavError, WavRejection, samples};

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = b"WAVE".iter().copied().chain(chunks.concat()).collect();
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn fmt_body(tag: u16) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&tag.to_le_bytes());
        body.extend_from_slice(&1_u16.to_le_bytes());
        body.extend_from_slice(&16_000_u32.to_le_bytes());
        body.extend_from_slice(&32_000_u32.to_le_bytes());
        body.extend_from_slice(&2_u16.to_le_bytes());
        body.extend_from_slice(&16_u16.to_le_bytes());
        body
    }

    fn extensible(subformat: u16) -> Vec<u8> {
        let mut body = fmt_body(0xFFFE);
        body.extend_from_slice(&22_u16.to_le_bytes());
        body.extend_from_slice(&16_u16.to_le_bytes());
        body.extend_from_slice(&4_u32.to_le_bytes());
        body.extend_from_slice(&subformat.to_le_bytes());
        body.extend_from_slice(&super::PCM_SUBFORMAT_TAIL);
        body
    }

    const DATA: [u8; 4] = [0x00, 0x40, 0x00, 0xC0];

    #[test]
    fn other_chunks_are_skipped() {
        let wav = riff(&[
            chunk(b"LIST", b"INFOISFT\x05\x00\x00\x00odd!\x00"),
            chunk(b"fmt ", &fmt_body(1)),
            chunk(b"fact", &[0; 3]),
            chunk(b"data", &DATA),
        ]);
        assert_eq!(samples(&wav), Ok(vec![0.5, -0.5]));
    }

    #[test]
    fn data_before_fmt_is_not_a_wav() {
        let wav = riff(&[chunk(b"data", &DATA), chunk(b"fmt ", &fmt_body(1))]);
        assert_eq!(samples(&wav), Err(WavError::Invalid(WavRejection::NotWav)));
    }

    #[test]
    fn extensible_pcm_is_accepted_and_other_subformats_are_not() {
        let pcm = riff(&[chunk(b"fmt ", &extensible(1)), chunk(b"data", &DATA)]);
        assert_eq!(samples(&pcm), Ok(vec![0.5, -0.5]));
        let float = riff(&[chunk(b"fmt ", &extensible(3)), chunk(b"data", &DATA)]);
        assert_eq!(
            samples(&float),
            Err(WavError::Invalid(WavRejection::NotPcm16))
        );
    }

    #[test]
    fn a_short_fmt_chunk_is_not_a_wav() {
        let wav = riff(&[chunk(b"fmt ", &fmt_body(1)[..14]), chunk(b"data", &DATA)]);
        assert_eq!(samples(&wav), Err(WavError::Invalid(WavRejection::NotWav)));
    }

    #[test]
    fn thirty_seconds_is_accepted_and_one_more_sample_is_too_long() {
        let data = vec![0; super::MAX_SAMPLES * 2];
        let wav = riff(&[chunk(b"fmt ", &fmt_body(1)), chunk(b"data", &data)]);
        assert_eq!(samples(&wav).map(|s| s.len()), Ok(super::MAX_SAMPLES));
        let data = vec![0; super::MAX_SAMPLES * 2 + 2];
        let wav = riff(&[chunk(b"fmt ", &fmt_body(1)), chunk(b"data", &data)]);
        assert_eq!(samples(&wav), Err(WavError::TooLong));
    }
}
