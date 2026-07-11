use std::f32::consts::TAU;

use crate::tuning::{F_HIGH, F_LOW, FPS, SAMPLE_RATE, SWEEP_S};

const AMPLITUDE: f32 = 0.5;
const SAMPLES_PER_BLOCK: usize = (SAMPLE_RATE / FPS) as usize;
const SAMPLES_PER_SWEEP: u64 = (SWEEP_S * SAMPLE_RATE as f32) as u64;

pub struct SweepSource {
    phase: f32,
    sample: u64,
}

impl SweepSource {
    pub fn new() -> Self {
        Self {
            phase: 0.0,
            sample: 0,
        }
    }

    #[cfg(test)]
    pub fn frequency(&self) -> f32 {
        frequency_at(self.sample as f32 / SAMPLE_RATE as f32)
    }

    pub fn next_block(&mut self) -> Vec<f32> {
        let mut out = Vec::with_capacity(SAMPLES_PER_BLOCK);
        for _ in 0..SAMPLES_PER_BLOCK {
            out.push(AMPLITUDE * self.phase.sin());
            let f = frequency_at(self.sample as f32 / SAMPLE_RATE as f32);
            self.phase = (self.phase + TAU * f / SAMPLE_RATE as f32) % TAU;
            self.sample = (self.sample + 1) % SAMPLES_PER_SWEEP;
        }
        out
    }
}

fn frequency_at(t: f32) -> f32 {
    F_LOW * (F_HIGH / F_LOW).powf(t / SWEEP_S)
}

#[cfg(test)]
mod tests {
    use super::{SAMPLES_PER_BLOCK, SweepSource, frequency_at};
    use crate::tuning::{F_HIGH, F_LOW, FPS, SWEEP_S};

    #[test]
    fn each_block_has_exact_sample_count() {
        let mut source = SweepSource::new();
        for _ in 0..5 {
            assert_eq!(source.next_block().len(), SAMPLES_PER_BLOCK);
        }
    }

    #[test]
    fn frequency_ramps_low_to_high_over_a_sweep() {
        assert_eq!(frequency_at(0.0), F_LOW);
        assert!((frequency_at(SWEEP_S) - F_HIGH).abs() < 1e-1);
    }

    #[test]
    fn source_frequency_starts_low_climbs_then_wraps() {
        let mut source = SweepSource::new();
        assert_eq!(source.frequency(), F_LOW);

        let blocks_per_sweep = (SWEEP_S * FPS as f32) as usize;
        for _ in 0..blocks_per_sweep / 2 {
            source.next_block();
        }
        let mid = source.frequency();
        assert!(mid > F_LOW && mid < F_HIGH);

        for _ in 0..blocks_per_sweep / 2 {
            source.next_block();
        }
        assert_eq!(source.frequency(), F_LOW);
    }
}
