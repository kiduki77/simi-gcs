//! Whisper log-mel features, the same values as the old GCS's `whisper_ct2_model.log_mel`.

/// Frames in Whisper's 30 s window.
#[allow(dead_code, reason = "G7-05 scaffold; the decoder uses it")]
pub(crate) const FRAMES: usize = 3000;

/// `n_mels` rows of [`FRAMES`] values, row-major: the `[n_mels, 3000]` input of one recording,
/// zero-padded to 30 s.
#[allow(dead_code, reason = "G7-05 scaffold; the decoder uses it")]
pub(crate) fn log_mel(samples: &[f32], n_mels: usize) -> Vec<f32> {
    let _ = (samples, n_mels);
    todo!("G7-05: log-mel features")
}
