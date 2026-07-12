use std::ops::Range;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::tuning::{
    DECAY_S, EQ_EXP, F_HIGH, F_LOW, FPS, GAIN, GAMMA, VISUAL_CONTENT_CAP, fft_length,
};

pub struct SpectrumAnalyser {
    sample_rate: u32,
    window: Vec<f32>,
    hann: Vec<f32>,
    fft: Arc<dyn Fft<f32>>,
    buffer: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    power_comp: f32,
    bins: Vec<Range<usize>>,
    eq: Vec<f32>,
    display: Vec<f32>,
    alpha: f32,
}

impl SpectrumAnalyser {
    pub fn new(sample_rate: u32, buckets: usize) -> Self {
        let window_len = fft_length(sample_rate);
        let buckets = effective_buckets(buckets, sample_rate);
        let hann: Vec<f32> = (0..window_len)
            .map(|i| 0.5 * (1.0 - (std::f32::consts::TAU * i as f32 / window_len as f32).cos()))
            .collect();
        let hann_sum: f32 = hann.iter().sum();
        let power_comp = (2.0 / hann_sum).powi(2);

        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(window_len);
        let scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];

        let edges = bucket_edges(sample_rate, buckets);
        let bin_hz = sample_rate as f32 / window_len as f32;
        let bins: Vec<Range<usize>> = (0..buckets)
            .map(|b| {
                let lo = (edges[b] / bin_hz).ceil() as usize;
                let hi = (edges[b + 1] / bin_hz).ceil() as usize;
                lo..hi
            })
            .collect();
        let eq: Vec<f32> = (0..buckets)
            .map(|b| ((edges[b] * edges[b + 1]).sqrt() / F_LOW).powf(EQ_EXP))
            .collect();
        let alpha = 0.1f32.powf(1.0 / (FPS as f32 * DECAY_S));

        Self {
            sample_rate,
            window: vec![0.0; window_len],
            hann,
            fft,
            buffer: vec![Complex::default(); window_len],
            scratch,
            power_comp,
            bins,
            eq,
            display: vec![0.0; buckets],
            alpha,
        }
    }

    pub fn buckets(&self) -> usize {
        self.display.len()
    }

    pub fn push_samples(&mut self, samples: &[f32]) {
        let window_len = self.window.len();
        let n = samples.len();
        if n >= window_len {
            self.window.copy_from_slice(&samples[n - window_len..]);
        } else if n > 0 {
            self.window.copy_within(n.., 0);
            self.window[window_len - n..].copy_from_slice(samples);
        }
    }

    pub fn tick(&mut self) -> &[f32] {
        for (slot, (&sample, &w)) in self
            .buffer
            .iter_mut()
            .zip(self.window.iter().zip(self.hann.iter()))
        {
            *slot = Complex::new(sample * w, 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.buffer, &mut self.scratch);

        for (b, level) in self.display.iter_mut().enumerate() {
            let range = self.bins[b].clone();
            let count = range.len();
            let raw = if count == 0 {
                0.0
            } else {
                let power: f32 = range
                    .map(|k| self.buffer[k].norm_sqr() * self.power_comp)
                    .sum();
                (power / count as f32) * self.eq[b]
            };
            let mapped = (GAIN * raw.powf(GAMMA)).clamp(0.0, 1.0);
            *level = mapped.max(self.alpha * *level);
        }
        &self.display
    }
}

impl crate::dsp::Visualiser for SpectrumAnalyser {
    fn push_samples(&mut self, samples: &[f32]) {
        SpectrumAnalyser::push_samples(self, samples);
    }

    fn tick(&mut self, width: usize) -> &[f32] {
        if width == 0 {
            return &[];
        }
        let effective = effective_buckets(width, self.sample_rate);
        if effective != self.buckets() {
            let window = std::mem::take(&mut self.window);
            *self = SpectrumAnalyser::new(self.sample_rate, effective);
            self.window = window;
        }
        SpectrumAnalyser::tick(self)
    }
}

pub fn effective_buckets(width: usize, sample_rate: u32) -> usize {
    let nyquist = sample_rate as f32 / 2.0;
    let f_high = F_HIGH.min(nyquist);
    let min_bw = sample_rate as f32 / fft_length(sample_rate) as f32;
    let cap = ((f_high - F_LOW) / min_bw).floor() as usize;
    width.min(cap).min(VISUAL_CONTENT_CAP)
}

fn bucket_edges(sample_rate: u32, buckets: usize) -> Vec<f32> {
    let nyquist = sample_rate as f32 / 2.0;
    let f_high = F_HIGH.min(nyquist);
    let min_bw = sample_rate as f32 / fft_length(sample_rate) as f32;
    let ratio = f_high / F_LOW;

    let mut edges: Vec<f32> = (0..=buckets)
        .map(|n| F_LOW * ratio.powf(n as f32 / buckets as f32))
        .collect();
    for n in 1..=buckets {
        let min_edge = edges[n - 1] + min_bw;
        if edges[n] < min_edge {
            edges[n] = min_edge;
        }
    }
    edges
}

#[cfg(test)]
mod tests {
    use super::{SpectrumAnalyser, bucket_edges, effective_buckets};
    use crate::tuning::{
        DECAY_S, EQ_EXP, F_HIGH, F_LOW, FPS, GAIN, GAMMA, VISUAL_CONTENT_CAP, fft_length,
    };

    const RATE: u32 = 48_000;
    const WINDOW: usize = fft_length(RATE);

    fn bin_centred_sine_len(k: usize, amplitude: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| amplitude * (std::f32::consts::TAU * k as f32 * i as f32 / len as f32).sin())
            .collect()
    }

    fn bin_centred_sine(k: usize, amplitude: f32) -> Vec<f32> {
        bin_centred_sine_len(k, amplitude, WINDOW)
    }

    fn assert_sine_peaks_at_computed_energy(rate: u32) {
        let window = fft_length(rate);
        let k0 = 21;
        let amplitude = 0.005;
        let buckets = 24;
        let mut analyser = SpectrumAnalyser::new(rate, buckets);
        analyser.push_samples(&bin_centred_sine_len(k0, amplitude, window));
        let levels = analyser.tick().to_vec();

        let edges = bucket_edges(rate, buckets);
        let bin_hz = rate as f32 / window as f32;
        let f0 = k0 as f32 * bin_hz;
        let target = (0..buckets)
            .find(|&b| edges[b] <= f0 && f0 < edges[b + 1])
            .unwrap();

        let mut power_sum = 0.0f32;
        let mut bin_count = 0usize;
        for k in 0..=window / 2 {
            let fk = k as f32 * bin_hz;
            if edges[target] <= fk && fk < edges[target + 1] {
                bin_count += 1;
                power_sum += if k == k0 {
                    amplitude * amplitude
                } else if k == k0 - 1 || k == k0 + 1 {
                    amplitude * amplitude / 4.0
                } else {
                    0.0
                };
            }
        }
        let f_centre = (edges[target] * edges[target + 1]).sqrt();
        let eq = (f_centre / F_LOW).powf(EQ_EXP);
        let raw = (power_sum / bin_count as f32) * eq;
        let expected = (GAIN * raw.powf(GAMMA)).clamp(0.0, 1.0);

        assert!(
            expected > 0.0 && expected < 1.0,
            "expected {expected} not mid-range"
        );
        let peak = levels
            .iter()
            .cloned()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
            .0;
        assert_eq!(peak, target, "peak bucket should contain the sine");
        assert!(
            (levels[target] - expected).abs() < 1e-3,
            "level {} vs expected {expected}",
            levels[target]
        );
    }

    #[test]
    fn bin_centred_sine_peaks_at_computed_energy() {
        assert_sine_peaks_at_computed_energy(RATE);
    }

    #[test]
    fn high_rate_sine_peaks_at_computed_energy() {
        assert_sine_peaks_at_computed_energy(96_000);
    }

    #[test]
    fn silent_release_decays_by_alpha_per_tick() {
        let k0 = 21;
        let mut analyser = SpectrumAnalyser::new(RATE, 24);
        analyser.push_samples(&bin_centred_sine(k0, 0.7));
        let level_0 = analyser.tick().to_vec();
        let peak = level_0
            .iter()
            .cloned()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
            .0;
        let level_0 = level_0[peak];

        analyser.push_samples(&vec![0.0; WINDOW]);
        let alpha = 0.1f32.powf(1.0 / (FPS as f32 * DECAY_S));
        let ticks = (FPS as f32 * DECAY_S).ceil() as i32 + 1;
        let mut last = level_0;
        let mut expected = level_0;
        for n in 1..=ticks {
            last = analyser.tick()[peak];
            expected *= alpha;
            assert!(
                (last - expected).abs() < 1e-5,
                "tick {n}: {last} vs {expected}"
            );
        }
        assert!(
            last < 0.1 * level_0,
            "did not fall below 10% within {ticks} ticks"
        );
    }

    #[test]
    fn chunked_pushes_match_a_single_push() {
        let signal = bin_centred_sine(21, 0.7);
        let mut whole = SpectrumAnalyser::new(RATE, 24);
        whole.push_samples(&signal);
        let expected = whole.tick().to_vec();

        let mut chunked = SpectrumAnalyser::new(RATE, 24);
        chunked.push_samples(&signal[..400]);
        chunked.push_samples(&signal[400..]);
        assert_eq!(chunked.tick(), expected.as_slice());
    }

    #[test]
    fn silence_gives_all_zero_buckets() {
        let mut analyser = SpectrumAnalyser::new(RATE, 24);
        let levels = analyser.tick();
        assert!(levels.iter().all(|&l| l == 0.0));
    }

    #[test]
    fn bucket_edges_are_monotonic_and_min_bandwidth_apart() {
        for rate in [44_100u32, 48_000] {
            let edges = bucket_edges(rate, 24);
            let min_bw = rate as f32 / WINDOW as f32;
            assert_eq!(edges[0], F_LOW);
            assert!((edges[edges.len() - 1] - F_HIGH).abs() < 1e-2);
            for pair in edges.windows(2) {
                assert!(
                    pair[1] - pair[0] >= min_bw - 1e-3,
                    "{pair:?} closer than {min_bw}"
                );
            }
        }
    }

    #[test]
    fn low_rate_clamps_top_edge_to_nyquist() {
        let edges = bucket_edges(8_000, 24);
        assert!((edges[edges.len() - 1] - 4_000.0).abs() < 1e-2);
    }

    #[test]
    fn effective_buckets_caps_below_at_and_above() {
        for rate in [44_100u32, 48_000] {
            let cap = effective_buckets(1_000_000, rate);
            assert_eq!(effective_buckets(30, rate), 30);
            assert_eq!(effective_buckets(cap, rate), cap);
            assert_eq!(effective_buckets(cap + 5_000, rate), cap);
        }
    }

    #[test]
    fn construction_caps_buckets_for_low_rates() {
        let cap = effective_buckets(1_000_000, 8_000);
        let mut analyser = SpectrumAnalyser::new(8_000, cap + 2);
        assert_eq!(analyser.buckets(), cap);
        analyser.push_samples(&[0.5; WINDOW]);
        analyser.tick();
    }

    #[test]
    fn sample_rate_reaches_construction_shifting_the_peak_bucket() {
        let signal = bin_centred_sine(23, 0.06);
        let peak = |rate: u32| {
            let mut analyser = SpectrumAnalyser::new(rate, 24);
            analyser.push_samples(&signal);
            analyser
                .tick()
                .iter()
                .cloned()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap()
                .0
        };
        assert_ne!(
            peak(48_000),
            peak(44_100),
            "same FFT bin maps to a different bucket per rate"
        );
    }

    #[test]
    fn tick_rebuilds_only_on_count_change() {
        use crate::dsp::Visualiser;
        let mut analyser = SpectrumAnalyser::new(RATE, effective_buckets(30, RATE));
        assert_eq!(analyser.buckets(), 30);
        Visualiser::tick(&mut analyser, 30);
        assert_eq!(analyser.buckets(), 30);

        let cap = effective_buckets(1_000_000, RATE);
        Visualiser::tick(&mut analyser, 1_000_000);
        assert_eq!(analyser.buckets(), cap);

        Visualiser::push_samples(&mut analyser, &bin_centred_sine(21, 0.7));
        let attacked = Visualiser::tick(&mut analyser, 1_000_000).to_vec();
        Visualiser::push_samples(&mut analyser, &vec![0.0; WINDOW]);
        let decayed = Visualiser::tick(&mut analyser, 900_000).to_vec();
        let alpha = 0.1f32.powf(1.0 / (FPS as f32 * DECAY_S));

        assert_eq!(analyser.buckets(), cap);
        for (i, (&actual, &before)) in decayed.iter().zip(attacked.iter()).enumerate() {
            assert!(
                (actual - alpha * before).abs() < 1e-5,
                "bucket {i}: effective-count-preserving resize rebuilt the envelope"
            );
        }
    }

    #[test]
    fn tick_preserves_window_across_width_change() {
        use crate::dsp::Visualiser;
        let signal = bin_centred_sine(21, 0.7);
        let start = effective_buckets(30, RATE);
        let target = effective_buckets(60, RATE);
        assert_ne!(start, target);

        let mut analyser = SpectrumAnalyser::new(RATE, start);
        Visualiser::push_samples(&mut analyser, &signal);
        let levels = Visualiser::tick(&mut analyser, 60).to_vec();
        assert_eq!(analyser.buckets(), target, "width change should rebuild");

        let mut fresh = SpectrumAnalyser::new(RATE, target);
        Visualiser::push_samples(&mut fresh, &signal);
        let expected = Visualiser::tick(&mut fresh, 60).to_vec();

        assert_eq!(levels, expected, "window must survive the rebuild");
        assert!(levels.iter().cloned().fold(0.0f32, f32::max) > 0.0);
    }

    #[test]
    fn unchanged_width_preserves_decay_state() {
        use crate::dsp::Visualiser;
        let mut analyser = SpectrumAnalyser::new(RATE, effective_buckets(24, RATE));
        Visualiser::push_samples(&mut analyser, &bin_centred_sine(21, 0.7));
        let peak = Visualiser::tick(&mut analyser, 24)
            .iter()
            .cloned()
            .fold(0.0f32, f32::max);
        assert!(peak > 0.0);

        Visualiser::push_samples(&mut analyser, &vec![0.0; WINDOW]);
        let decayed = Visualiser::tick(&mut analyser, 24)
            .iter()
            .cloned()
            .fold(0.0f32, f32::max);
        assert!(
            decayed > 0.0 && decayed < peak,
            "unchanged width must not rebuild: decay {decayed} vs {peak}"
        );
    }

    #[test]
    fn zero_width_tick_idles_then_recovers() {
        use crate::dsp::Visualiser;
        let alpha = 0.1f32.powf(1.0 / (FPS as f32 * DECAY_S));
        let mut analyser = SpectrumAnalyser::new(RATE, effective_buckets(24, RATE));

        Visualiser::push_samples(&mut analyser, &bin_centred_sine(21, 0.7));
        let attacked = Visualiser::tick(&mut analyser, 24).to_vec();
        let peak = attacked.iter().cloned().fold(0.0f32, f32::max);
        assert!(peak > 0.0, "attack must establish a non-zero display");

        Visualiser::push_samples(&mut analyser, &vec![0.0; WINDOW]);

        assert!(Visualiser::tick(&mut analyser, 0).is_empty());
        assert_eq!(analyser.buckets(), 24, "zero-width tick must not resize");

        let decayed = Visualiser::tick(&mut analyser, 24).to_vec();
        for (i, (&d, &a)) in decayed.iter().zip(attacked.iter()).enumerate() {
            assert!(
                (d - alpha * a).abs() < 1e-5,
                "bucket {i}: zero tick advanced envelope: {d} vs one step {}",
                alpha * a
            );
        }
        assert!(
            decayed.iter().cloned().fold(0.0f32, f32::max) < peak,
            "window and envelope must survive the zero tick"
        );
    }

    #[test]
    fn zero_width_tick_retains_pushed_window() {
        use crate::dsp::Visualiser;
        let signal = bin_centred_sine(21, 0.7);

        let mut analyser = SpectrumAnalyser::new(RATE, effective_buckets(24, RATE));
        Visualiser::push_samples(&mut analyser, &signal);
        assert!(Visualiser::tick(&mut analyser, 0).is_empty());
        let recovered = Visualiser::tick(&mut analyser, 24).to_vec();

        let mut fresh = SpectrumAnalyser::new(RATE, effective_buckets(24, RATE));
        Visualiser::push_samples(&mut fresh, &signal);
        let expected = Visualiser::tick(&mut fresh, 24).to_vec();

        assert_eq!(
            recovered, expected,
            "zero-width tick must not clear the pushed sample window"
        );
        assert!(
            recovered.iter().cloned().fold(0.0f32, f32::max) > 0.0,
            "retained window must produce a non-zero display"
        );
    }

    #[test]
    fn fft_length_matches_rate_bands_and_bounds_bin_width() {
        let baseline = 48_000.0 / 4096.0;
        for (rate, expected) in [
            (44_100u32, 4_096usize),
            (48_000, 4_096),
            (88_200, 8_192),
            (96_000, 8_192),
            (176_400, 16_384),
            (192_000, 16_384),
            (352_800, 32_768),
            (384_000, 32_768),
        ] {
            assert_eq!(fft_length(rate), expected, "rate {rate}");
            assert!(
                rate as f32 / expected as f32 <= baseline,
                "bin width at {rate} exceeds baseline"
            );
        }
    }

    #[test]
    fn display_buckets_hard_cap_at_846() {
        assert_eq!(effective_buckets(1_000_000, 44_100), VISUAL_CONTENT_CAP);
        assert_eq!(effective_buckets(500, 44_100), 500);
        assert_eq!(
            effective_buckets(VISUAL_CONTENT_CAP + 200, 44_100),
            VISUAL_CONTENT_CAP
        );
    }

    #[test]
    fn high_rate_caps_display_and_uses_resolved_resolution() {
        let rate = 192_000;
        assert_eq!(fft_length(rate), 16_384);
        let cap = effective_buckets(1_000_000, rate);
        assert_eq!(cap, VISUAL_CONTENT_CAP);

        let edges = bucket_edges(rate, cap);
        let min_bw = rate as f32 / 16_384.0;
        assert!(
            (edges[edges.len() - 1] - F_HIGH).abs() < 1e-2,
            "top edge must retain 10 kHz"
        );
        for pair in edges.windows(2) {
            assert!(
                pair[1] - pair[0] >= min_bw - 1e-3,
                "{pair:?} closer than resolved min bandwidth {min_bw}"
            );
        }
    }
}
