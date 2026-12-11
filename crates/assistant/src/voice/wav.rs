//! WAV checks. Sample counts come from the bytes present, never from a header size field.

/// Why a body is not audio this route accepts, in the order the checks run.
#[allow(dead_code, reason = "G7-05 scaffold; the route constructs it")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavRejection {
    NotWav,
    NotPcm16,
    NotMono,
    Not16khz,
    Empty,
}

#[allow(dead_code, reason = "G7-05 scaffold; the route constructs it")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WavError {
    Invalid(WavRejection),
    /// More than 30 s of samples are present.
    TooLong,
}

/// The samples of a 16 kHz mono PCM16 WAV, scaled to `[-1, 1)`.
#[allow(dead_code, reason = "G7-05 scaffold; the route uses it")]
pub(crate) fn samples(wav: &[u8]) -> Result<Vec<f32>, WavError> {
    let _ = wav;
    todo!("G7-05: read the WAV")
}
