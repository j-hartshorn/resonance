use crate::tuning::PEAK_CEILING;

pub(crate) fn mix(voices: &[Vec<f32>]) -> Vec<f32> {
    let length = voices.iter().map(Vec::len).max().unwrap_or(0);
    // Summed and scaled in f64: f32 sums can overflow to infinity, and f32
    // scaling can round the peak one ULP above the ceiling.
    let mut summed = vec![0.0f64; length];
    for voice in voices {
        for (out, sample) in summed.iter_mut().zip(voice) {
            *out += f64::from(*sample);
        }
    }
    let peak = summed
        .iter()
        .fold(0.0f64, |acc, sample| acc.max(sample.abs()));
    let ceiling = f64::from(PEAK_CEILING);
    if peak > ceiling {
        let scale = ceiling / peak;
        for sample in &mut summed {
            *sample *= scale;
        }
    }
    summed.into_iter().map(|sample| sample as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::mix;
    use crate::tuning::PEAK_CEILING;

    fn peak(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0f32, |acc, sample| acc.max(sample.abs()))
    }

    #[test]
    fn two_voices_sum_per_sample() {
        let voices = vec![vec![0.1, 0.2], vec![0.3, 0.4]];
        assert_eq!(mix(&voices), vec![0.1 + 0.3, 0.2 + 0.4]);
    }

    #[test]
    fn shorter_voice_contributes_zeros_past_its_end() {
        let voices = vec![vec![0.1, 0.2, 0.3], vec![0.5]];
        let mixed = mix(&voices);
        assert_eq!(mixed.len(), 3);
        assert_eq!(mixed, vec![0.1 + 0.5, 0.2, 0.3]);
    }

    #[test]
    fn one_voice_passes_through_identically() {
        let voice = vec![0.1, -0.2, 0.3, -0.4];
        assert_eq!(mix(std::slice::from_ref(&voice)), voice);
    }

    #[test]
    fn sum_above_ceiling_is_scaled_to_the_ceiling_preserving_ratios() {
        let voices = vec![
            vec![-0.500_179_1, -0.250_089_56],
            vec![-0.500_179_1, -0.250_089_56],
        ];
        let mixed = mix(&voices);
        assert!(
            peak(&mixed) <= PEAK_CEILING,
            "peak {} must never exceed the ceiling {PEAK_CEILING}",
            peak(&mixed)
        );
        assert!(
            (peak(&mixed) - PEAK_CEILING).abs() < 1e-6,
            "peak {} should equal the ceiling {PEAK_CEILING}",
            peak(&mixed)
        );
        assert!((mixed[0] / mixed[1] - 2.0).abs() < 1e-6);
    }

    #[test]
    fn sum_below_ceiling_is_bit_identical() {
        let voices = vec![vec![0.3, 0.2], vec![0.1, 0.1]];
        let expected = vec![0.3 + 0.1, 0.2 + 0.1];
        assert!(peak(&expected) <= PEAK_CEILING);
        assert_eq!(mix(&voices), expected);
    }

    #[test]
    fn all_silent_sum_stays_silent() {
        let voices = vec![vec![0.0, 0.0, 0.0], vec![0.0, 0.0, 0.0]];
        assert_eq!(mix(&voices), vec![0.0, 0.0, 0.0]);
    }

    #[test]
    fn overflowing_sum_stays_finite_at_the_ceiling() {
        let voices = vec![vec![f32::MAX, 0.5], vec![f32::MAX, 0.5]];
        let mixed = mix(&voices);
        assert!(
            mixed.iter().all(|sample| sample.is_finite()),
            "got {mixed:?}"
        );
        assert!((peak(&mixed) - PEAK_CEILING).abs() < 1e-6);
    }

    #[test]
    fn opposite_phase_voices_cancel() {
        let voices = vec![vec![0.5, -0.5], vec![-0.5, 0.5]];
        assert_eq!(mix(&voices), vec![0.0, 0.0]);
    }
}
