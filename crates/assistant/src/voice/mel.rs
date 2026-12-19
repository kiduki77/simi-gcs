//! Whisper log-mel features, the same values as the old GCS's `whisper_ct2_model.log_mel`.

use std::sync::Arc;

use realfft::RealFftPlanner;

use super::wav::{MAX_SAMPLES, SAMPLE_RATE};

/// Frames in Whisper's 30 s window.
pub(crate) const FRAMES: usize = 3000;
const N_FFT: usize = 400;
const HOP: usize = 160;
const BINS: usize = N_FFT / 2 + 1;

/// One triangular filter: its weights over the FFT bins from `first`.
struct Filter {
    first: usize,
    weights: Vec<f64>,
}

/// Slaney-style mel scale, as librosa and the old GCS compute it.
fn hz_to_mel(hz: f64) -> f64 {
    let log_step = 6.4_f64.ln() / 27.0;
    if hz >= 1000.0 {
        1000.0 * 3.0 / 200.0 + (hz / 1000.0).ln() / log_step
    } else {
        hz * 3.0 / 200.0
    }
}

fn mel_to_hz(mel: f64) -> f64 {
    let log_step = 6.4_f64.ln() / 27.0;
    let log_start_mel = 1000.0 / (200.0 / 3.0);
    if mel >= log_start_mel {
        1000.0 * (log_step * (mel - log_start_mel)).exp()
    } else {
        200.0 / 3.0 * mel
    }
}

/// The old `_mel_filters`: computed in f64 and stored as f32, as numpy did.
fn filters(n_mels: usize) -> Vec<Filter> {
    let nyquist = f64::from(SAMPLE_RATE) / 2.0;
    let step = nyquist / (BINS - 1) as f64;
    let (low, high) = (hz_to_mel(0.0), hz_to_mel(nyquist));
    let edges: Vec<f64> = (0..n_mels + 2)
        .map(|i| mel_to_hz(low + (high - low) * i as f64 / (n_mels + 1) as f64))
        .collect();
    (0..n_mels)
        .map(|m| {
            let norm = 2.0 / (edges[m + 2] - edges[m]);
            let weights: Vec<f64> = (0..BINS)
                .map(|k| {
                    let freq = step * k as f64;
                    let lower = (freq - edges[m]) / (edges[m + 1] - edges[m]);
                    let upper = (edges[m + 2] - freq) / (edges[m + 2] - edges[m + 1]);
                    f64::from((lower.min(upper).max(0.0) * norm) as f32)
                })
                .collect();
            let first = weights.iter().position(|&w| w != 0.0).unwrap_or(BINS);
            let last = weights
                .iter()
                .rposition(|&w| w != 0.0)
                .map_or(first, |at| at + 1);
            Filter {
                first,
                weights: weights[first..last].to_vec(),
            }
        })
        .collect()
}

/// The power spectrum of each of the 3000 frames: the audio cut or zero-padded to 30 s, then
/// reflect-padded by half a window on each side.
fn power(samples: &[f32]) -> Vec<[f64; BINS]> {
    let mut audio = vec![0.0_f32; MAX_SAMPLES];
    let kept = samples.len().min(MAX_SAMPLES);
    audio[..kept].copy_from_slice(&samples[..kept]);
    let half = N_FFT / 2;
    let padded: Vec<f32> = (0..MAX_SAMPLES + N_FFT)
        .map(|i| {
            let at = if i < half {
                half - i
            } else if i - half >= MAX_SAMPLES {
                2 * (MAX_SAMPLES - 1) - (i - half)
            } else {
                i - half
            };
            audio[at]
        })
        .collect();
    let window: Vec<f32> = (0..N_FFT)
        .map(|n| (0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / N_FFT as f64).cos()) as f32)
        .collect();

    let fft: Arc<dyn realfft::RealToComplex<f64>> = RealFftPlanner::new().plan_fft_forward(N_FFT);
    let mut input = fft.make_input_vec();
    let mut spectrum = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();
    (0..FRAMES)
        .map(|frame| {
            let start = frame * HOP;
            for ((slot, &sample), &w) in input
                .iter_mut()
                .zip(&padded[start..start + N_FFT])
                .zip(&window)
            {
                *slot = f64::from(sample * w);
            }
            fft.process_with_scratch(&mut input, &mut spectrum, &mut scratch)
                .expect("buffers made by the plan");
            let mut bins = [0.0; BINS];
            for (bin, value) in bins.iter_mut().zip(&spectrum) {
                *bin = value.norm_sqr();
            }
            bins
        })
        .collect()
}

/// `n_mels` rows of [`FRAMES`] values, row-major: the `[n_mels, 3000]` input of one recording,
/// zero-padded to 30 s.
pub(crate) fn log_mel(samples: &[f32], n_mels: usize) -> Vec<f32> {
    let power = power(samples);
    let mut log_spec = vec![0.0_f64; n_mels * FRAMES];
    for (m, filter) in filters(n_mels).iter().enumerate() {
        for (frame, bins) in power.iter().enumerate() {
            let energy: f64 = filter
                .weights
                .iter()
                .zip(&bins[filter.first..])
                .map(|(w, p)| w * p)
                .sum();
            log_spec[m * FRAMES + frame] = energy.max(1e-10).log10();
        }
    }
    let floor = log_spec.iter().copied().fold(f64::NEG_INFINITY, f64::max) - 8.0;
    log_spec
        .into_iter()
        .map(|value| ((value.max(floor) + 4.0) / 4.0) as f32)
        .collect()
}
