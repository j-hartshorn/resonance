use std::collections::VecDeque;

use crate::tuning::{AMPLITUDE_FLOOR, AMPLITUDE_GAIN, AMPLITUDE_GAMMA, VISUAL_CONTENT_CAP};

pub struct AmplitudeMeter {
    sum_sq: f64,
    count: usize,
    history: VecDeque<f32>,
    output: Vec<f32>,
}

impl AmplitudeMeter {
    pub fn new() -> Self {
        Self {
            sum_sq: 0.0,
            count: 0,
            history: VecDeque::with_capacity(VISUAL_CONTENT_CAP),
            output: Vec::new(),
        }
    }
}

impl Default for AmplitudeMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::dsp::Visualiser for AmplitudeMeter {
    fn push_samples(&mut self, samples: &[f32]) {
        for &s in samples {
            self.sum_sq += (s as f64) * (s as f64);
        }
        self.count += samples.len();
    }

    fn tick(&mut self, width: usize) -> &[f32] {
        if width == 0 {
            return &[];
        }
        let level = if self.count == 0 {
            self.history.back().copied().unwrap_or(0.0)
        } else {
            let rms = (self.sum_sq / self.count as f64).sqrt() as f32;
            let raw_mapped = (AMPLITUDE_GAIN * rms.powf(AMPLITUDE_GAMMA)).clamp(0.0, 1.0);
            ((raw_mapped - AMPLITUDE_FLOOR) / (1.0 - AMPLITUDE_FLOOR)).clamp(0.0, 1.0)
        };
        self.sum_sq = 0.0;
        self.count = 0;
        if self.history.len() == VISUAL_CONTENT_CAP {
            self.history.pop_front();
        }
        self.history.push_back(level);

        self.output.clear();
        self.output.resize(width, 0.0);
        let n = self.history.len().min(width);
        for i in 0..n {
            self.output[width - 1 - i] = self.history[self.history.len() - 1 - i];
        }
        &self.output
    }
}

#[cfg(test)]
mod tests {
    use super::AmplitudeMeter;
    use crate::dsp::Visualiser;
    use crate::tuning::{AMPLITUDE_FLOOR, AMPLITUDE_GAIN, AMPLITUDE_GAMMA, VISUAL_CONTENT_CAP};

    fn level_for_rms(rms: f32) -> f32 {
        let raw_mapped = (AMPLITUDE_GAIN * rms.powf(AMPLITUDE_GAMMA)).clamp(0.0, 1.0);
        ((raw_mapped - AMPLITUDE_FLOOR) / (1.0 - AMPLITUDE_FLOOR)).clamp(0.0, 1.0)
    }

    fn rms_for_mapped(mapped: f32) -> f32 {
        (mapped / AMPLITUDE_GAIN).powf(1.0 / AMPLITUDE_GAMMA)
    }

    #[test]
    fn floor_gates_low_levels_then_rescales_smoothly() {
        let below = rms_for_mapped(AMPLITUDE_FLOOR * 0.5);
        let at = rms_for_mapped(AMPLITUDE_FLOOR);
        let above = rms_for_mapped(0.55);

        let mut meter = AmplitudeMeter::new();

        Visualiser::push_samples(&mut meter, &vec![below; 256]);
        assert!(Visualiser::tick(&mut meter, 1)[0].abs() < 1e-6);

        Visualiser::push_samples(&mut meter, &vec![at; 256]);
        assert!(Visualiser::tick(&mut meter, 1)[0].abs() < 1e-6);

        Visualiser::push_samples(&mut meter, &vec![above; 256]);
        let expected = (0.55 - AMPLITUDE_FLOOR) / (1.0 - AMPLITUDE_FLOOR);
        let out = Visualiser::tick(&mut meter, 1);
        assert!((out[0] - expected).abs() < 1e-6, "{} vs {expected}", out[0]);
    }

    fn assert_close(actual: &[f32], expected: &[f32]) {
        assert_eq!(
            actual.len(),
            expected.len(),
            "length {actual:?} vs {expected:?}"
        );
        for (i, (&x, &e)) in actual.iter().zip(expected).enumerate() {
            assert!((x - e).abs() < 1e-6, "index {i}: {x} vs {e}");
        }
    }

    #[test]
    fn constant_signal_maps_to_derived_level() {
        let rms = (0.5 / AMPLITUDE_GAIN).powf(1.0 / AMPLITUDE_GAMMA);
        let expected = level_for_rms(rms);
        let mut meter = AmplitudeMeter::new();
        Visualiser::push_samples(&mut meter, &vec![rms; 512]);
        let levels = Visualiser::tick(&mut meter, 1);
        assert_eq!(levels.len(), 1);
        assert!(
            (levels[0] - expected).abs() < 1e-6,
            "{} vs {expected}",
            levels[0]
        );
        assert!(
            levels[0] > 0.0 && levels[0] < 1.0,
            "expected mid-range, got {}",
            levels[0]
        );
    }

    #[test]
    fn silence_maps_to_zero() {
        let audible = 0.02;
        let mut meter = AmplitudeMeter::new();
        Visualiser::push_samples(&mut meter, &vec![audible; 512]);
        let prior = Visualiser::tick(&mut meter, 1)[0];
        assert!(prior > 0.0);

        Visualiser::push_samples(&mut meter, &vec![0.0; 512]);
        assert_eq!(Visualiser::tick(&mut meter, 2), &[prior, 0.0]);
    }

    #[test]
    fn tick_without_samples_repeats_the_last_level() {
        let rms = 0.02;
        let level = level_for_rms(rms);
        let mut meter = AmplitudeMeter::new();

        Visualiser::push_samples(&mut meter, &vec![rms; 256]);
        assert_close(Visualiser::tick(&mut meter, 2), &[0.0, level]);
        assert_close(Visualiser::tick(&mut meter, 2), &[level, level]);
    }

    #[test]
    fn chunked_pushes_match_single_push() {
        let signal: Vec<f32> = (0..900).map(|i| ((i as f32) * 0.01).sin() * 0.3).collect();
        let mut whole = AmplitudeMeter::new();
        Visualiser::push_samples(&mut whole, &signal);
        let expected = Visualiser::tick(&mut whole, 1).to_vec();

        let mut chunked = AmplitudeMeter::new();
        Visualiser::push_samples(&mut chunked, &signal[..400]);
        Visualiser::push_samples(&mut chunked, &signal[400..]);
        assert_eq!(Visualiser::tick(&mut chunked, 1), expected.as_slice());
    }

    #[test]
    fn ticks_scroll_history_with_newest_last() {
        let (a, b, c, d) = (0.01f32, 0.02, 0.03, 0.015);
        let (la, lb, lc, ld) = (
            level_for_rms(a),
            level_for_rms(b),
            level_for_rms(c),
            level_for_rms(d),
        );
        let mut meter = AmplitudeMeter::new();

        Visualiser::push_samples(&mut meter, &vec![a; 256]);
        assert_close(Visualiser::tick(&mut meter, 3), &[0.0, 0.0, la]);

        Visualiser::push_samples(&mut meter, &vec![b; 256]);
        assert_close(Visualiser::tick(&mut meter, 3), &[0.0, la, lb]);

        // shrink: newest suffix only
        Visualiser::push_samples(&mut meter, &vec![c; 256]);
        assert_close(Visualiser::tick(&mut meter, 1), &[lc]);

        // widen: retained older entries revealed behind zero-padding
        Visualiser::push_samples(&mut meter, &vec![d; 256]);
        assert_close(Visualiser::tick(&mut meter, 6), &[0.0, 0.0, la, lb, lc, ld]);
    }

    #[test]
    fn returns_exact_width_zero_padded_below_and_at_cap() {
        let v = 0.02f32;
        let level = level_for_rms(v);
        let mut meter = AmplitudeMeter::new();

        Visualiser::push_samples(&mut meter, &vec![v; 256]);
        let below = Visualiser::tick(&mut meter, VISUAL_CONTENT_CAP - 1).to_vec();
        assert_eq!(below.len(), VISUAL_CONTENT_CAP - 1);
        assert!((below[below.len() - 1] - level).abs() < 1e-6);
        assert!(below[..below.len() - 1].iter().all(|&x| x == 0.0));

        Visualiser::push_samples(&mut meter, &vec![v; 256]);
        let at = Visualiser::tick(&mut meter, VISUAL_CONTENT_CAP).to_vec();
        assert_eq!(at.len(), VISUAL_CONTENT_CAP);
        assert!((at[at.len() - 1] - level).abs() < 1e-6);
        assert!((at[at.len() - 2] - level).abs() < 1e-6);
        assert!(at[..at.len() - 2].iter().all(|&x| x == 0.0));
    }

    #[test]
    fn history_caps_at_visual_content_cap_evicting_oldest() {
        let total = VISUAL_CONTENT_CAP + 10;
        let rms_at = |i: usize| 0.001 + (i as f32) * 8e-5;
        let mut meter = AmplitudeMeter::new();
        for i in 0..total - 1 {
            Visualiser::push_samples(&mut meter, &vec![rms_at(i); 64]);
            Visualiser::tick(&mut meter, 1);
        }
        Visualiser::push_samples(&mut meter, &vec![rms_at(total - 1); 64]);
        let wide = Visualiser::tick(&mut meter, VISUAL_CONTENT_CAP + 1).to_vec();

        let retained: Vec<f32> = (total - VISUAL_CONTENT_CAP..total)
            .map(|i| level_for_rms(rms_at(i)))
            .collect();
        assert!(
            retained.iter().all(|&l| l > 0.0 && l < 1.0),
            "values must be non-clamped so eviction order is observable"
        );
        let mut expected = vec![0.0];
        expected.extend(retained);
        assert_close(&wide, &expected);

        let oldest = level_for_rms(rms_at(0));
        assert!(
            wide.iter().all(|&x| (x - oldest).abs() >= 1e-6),
            "oldest entry should have been evicted"
        );
    }

    #[test]
    fn zero_width_tick_is_empty_and_preserves_accumulator() {
        let prior = 0.02f32;
        let (c1, c2) = (0.01f32, 0.03f32);
        let prior_level = level_for_rms(prior);
        let combined_rms = ((c1 * c1 + c2 * c2) / 2.0).sqrt();
        let combined_level = level_for_rms(combined_rms);

        let mut meter = AmplitudeMeter::new();
        Visualiser::push_samples(&mut meter, &vec![prior; 256]);
        Visualiser::tick(&mut meter, 1);

        Visualiser::push_samples(&mut meter, &vec![c1; 256]);
        assert!(Visualiser::tick(&mut meter, 0).is_empty());

        Visualiser::push_samples(&mut meter, &vec![c2; 256]);
        assert_close(
            Visualiser::tick(&mut meter, 3),
            &[0.0, prior_level, combined_level],
        );
    }
}
