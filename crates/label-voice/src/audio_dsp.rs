//! Audio DSP utilities: earcon synthesis, PCM resampling, and gain scaling.

use std::f64::consts::PI;

const EARCON_AMPLITUDE: f64 = 10_000.0;
const GAIN_MIN: f32 = 0.2;
const GAIN_MAX: f32 = 1.5;

/// Predefined auditory feedback tones for voice interaction states.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarconKind {
    /// Rising chime played when capture opens for spoken input.
    ReadyToSpeak,
    /// Falling chime played when capture closes.
    StopCapture,
    /// Confirmation chime played when a print job is dispatched.
    PrintDispatched,
    /// Low tone played when a voice or hardware error occurs.
    ErrorTone,
    /// Short click played on volume adjustment steps.
    VolumeTick,
}

/// Synthesizes a Hann-windowed sine earcon as mono signed 16-bit PCM.
///
/// Returns an empty vector if `sample_rate_hz == 0`.
#[must_use]
pub fn synthesize_earcon_pcm(kind: EarconKind, sample_rate_hz: u32) -> Vec<i16> {
    if sample_rate_hz == 0 {
        return Vec::new();
    }
    let segments: &[(f64, u32)] = match kind {
        EarconKind::ReadyToSpeak => &[(660.0, 70), (880.0, 90)],
        EarconKind::StopCapture => &[(880.0, 60), (587.33, 80)],
        EarconKind::PrintDispatched => &[(523.25, 55), (659.25, 55), (783.99, 85)],
        EarconKind::ErrorTone => &[(330.0, 90), (0.0, 30), (220.0, 120)],
        EarconKind::VolumeTick => &[(1000.0, 30)],
    };
    let mut out = Vec::new();
    for &(freq_hz, duration_ms) in segments {
        append_hann_tone(&mut out, freq_hz, duration_ms, sample_rate_hz);
    }
    out
}

fn append_hann_tone(out: &mut Vec<i16>, freq_hz: f64, duration_ms: u32, sample_rate_hz: u32) {
    let total = (u64::from(sample_rate_hz) * u64::from(duration_ms)) / 1000;
    let count = usize::try_from(total).unwrap_or(usize::MAX);
    if count == 0 {
        return;
    }
    out.reserve(count);
    if freq_hz <= 0.0 {
        out.resize(out.len() + count, 0);
        return;
    }
    let denom = if count > 1 { (count - 1) as f64 } else { 1.0 };
    let rate = f64::from(sample_rate_hz);
    for idx in 0..count {
        let pos = idx as f64;
        let window = if count > 1 {
            0.5 * (1.0 - ((2.0 * PI * pos) / denom).cos())
        } else {
            1.0
        };
        let phase = (2.0 * PI * freq_hz * pos) / rate;
        let val = EARCON_AMPLITUDE * window * phase.sin();
        out.push(clamp_round_i16(val));
    }
}

/// Linearly resamples mono signed 16-bit PCM between sample rates.
///
/// Returns an empty vector if `samples` is empty or either rate is zero.
#[must_use]
pub fn resample_s16le(samples: &[i16], src_rate_hz: u32, dst_rate_hz: u32) -> Vec<i16> {
    if samples.is_empty() || src_rate_hz == 0 || dst_rate_hz == 0 {
        return Vec::new();
    }
    if src_rate_hz == dst_rate_hz {
        return samples.to_vec();
    }
    let out_len_u128 = (samples.len() as u128 * u128::from(dst_rate_hz)) / u128::from(src_rate_hz);
    let out_len = usize::try_from(out_len_u128).unwrap_or(usize::MAX);
    if out_len == 0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(out_len);
    let src_rate = f64::from(src_rate_hz);
    let dst_rate = f64::from(dst_rate_hz);
    let last_idx = samples.len() - 1;

    for idx in 0..out_len {
        let src_pos = ((idx as f64) * src_rate) / dst_rate;
        let idx0 = (src_pos.floor() as usize).min(last_idx);
        let idx1 = (idx0 + 1).min(last_idx);
        let frac = (src_pos - (idx0 as f64)).clamp(0.0, 1.0);
        let s0 = f64::from(samples[idx0]);
        let s1 = f64::from(samples[idx1]);
        let interp = s0 + ((s1 - s0) * frac);
        out.push(clamp_round_i16(interp));
    }
    out
}

/// Applies gain clamped to `0.2..=1.5` in place with saturating `i16` bounds.
pub fn apply_gain_s16le(samples: &mut [i16], gain: f32) {
    let safe_gain = if gain.is_nan() {
        1.0
    } else {
        gain.clamp(GAIN_MIN, GAIN_MAX)
    };
    let factor = f64::from(safe_gain);
    for sample in samples.iter_mut() {
        let scaled = f64::from(*sample) * factor;
        *sample = clamp_round_i16(scaled);
    }
}

fn clamp_round_i16(value: f64) -> i16 {
    #[allow(clippy::cast_possible_truncation)]
    {
        value
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resample_s16le_8k_to_16k_and_24k_to_16k_lengths() {
        let src_8k = vec![1000_i16; 160]; // 20 ms @ 8 kHz
        let up_16k = resample_s16le(&src_8k, 8_000, 16_000);
        assert_eq!(up_16k.len(), 320);

        let src_24k = vec![-1000_i16; 480]; // 20 ms @ 24 kHz
        let down_16k = resample_s16le(&src_24k, 24_000, 16_000);
        assert_eq!(down_16k.len(), 320);
    }

    #[test]
    fn test_resample_s16le_interpolates_and_handles_edge_cases() {
        assert!(resample_s16le(&[], 16_000, 24_000).is_empty());
        assert!(resample_s16le(&[100, 200], 0, 16_000).is_empty());
        assert!(resample_s16le(&[100, 200], 16_000, 0).is_empty());

        let passthrough = resample_s16le(&[10, -20, 30], 16_000, 16_000);
        assert_eq!(passthrough, vec![10, -20, 30]);

        let ramp = resample_s16le(&[0, 1000], 8_000, 16_000);
        assert_eq!(ramp.len(), 4);
        assert_eq!(ramp[0], 0);
        assert_eq!(ramp[1], 500);
        assert_eq!(ramp[2], 1000);
        assert_eq!(ramp[3], 1000);
    }

    #[test]
    fn test_apply_gain_saturates_without_wrapping() {
        let mut pcm = vec![28_000_i16, -28_000_i16];
        apply_gain_s16le(&mut pcm, 1.5);
        assert_eq!(pcm, vec![i16::MAX, i16::MIN]);
    }

    #[test]
    fn test_apply_gain_clamps_range() {
        let mut high = vec![10_000_i16];
        apply_gain_s16le(&mut high, 5.0);
        assert_eq!(high, vec![15_000_i16]);

        let mut low = vec![10_000_i16];
        apply_gain_s16le(&mut low, 0.01);
        assert_eq!(low, vec![2_000_i16]);

        let mut nan_gain = vec![1234_i16];
        apply_gain_s16le(&mut nan_gain, f32::NAN);
        assert_eq!(nan_gain, vec![1234_i16]);
    }

    #[test]
    fn test_synthesize_earcons_non_empty_and_bounded() {
        let kinds = [
            EarconKind::ReadyToSpeak,
            EarconKind::StopCapture,
            EarconKind::PrintDispatched,
            EarconKind::ErrorTone,
            EarconKind::VolumeTick,
        ];
        for kind in kinds {
            let pcm = synthesize_earcon_pcm(kind, 24_000);
            assert!(!pcm.is_empty(), "{kind:?} should produce samples");
            assert!(
                pcm.iter().any(|&s| s != 0),
                "{kind:?} should contain non-zero audio"
            );
            assert!(
                pcm.iter().all(|&s| s.abs() < 20_000),
                "{kind:?} should remain comfortably below clipping"
            );
        }
        assert!(synthesize_earcon_pcm(EarconKind::ReadyToSpeak, 0).is_empty());
    }
}
