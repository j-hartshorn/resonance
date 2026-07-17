use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

const CHUNK_FRAMES: usize = 1024;

#[derive(Debug)]
pub(crate) struct ResampleError(#[allow(dead_code)] String);

pub(crate) struct StreamResampler {
    source_rate: u32,
    target_rate: u32,
    engine: Option<Engine>,
}

impl StreamResampler {
    pub(crate) fn new(source_rate: u32, target_rate: u32) -> Result<Self, ResampleError> {
        let engine = build_engine(source_rate, target_rate)?;
        Ok(StreamResampler {
            source_rate,
            target_rate,
            engine,
        })
    }

    pub(crate) fn push(&mut self, input: &[f32], output: &mut Vec<f32>) {
        match &mut self.engine {
            None => output.extend_from_slice(input),
            Some(engine) => engine.push(input, output),
        }
    }

    pub(crate) fn set_source_rate(&mut self, rate: u32) -> Result<(), ResampleError> {
        if rate == self.source_rate {
            return Ok(());
        }
        self.source_rate = rate;
        self.engine = build_engine(rate, self.target_rate)?;
        Ok(())
    }
}

fn build_engine(source_rate: u32, target_rate: u32) -> Result<Option<Engine>, ResampleError> {
    if source_rate == target_rate {
        Ok(None)
    } else {
        Ok(Some(Engine::new(source_rate, target_rate)?))
    }
}

struct Engine {
    fft: Fft<f32>,
    chunk_in: usize,
    scratch_frames: usize,
    input: Vec<f32>,
    scratch: Vec<f32>,
    to_trim: usize,
}

impl Engine {
    fn new(source_rate: u32, target_rate: u32) -> Result<Engine, ResampleError> {
        let fft = Fft::<f32>::new(
            source_rate as usize,
            target_rate as usize,
            CHUNK_FRAMES,
            1,
            FixedSync::Input,
        )
        .map_err(|err| ResampleError(err.to_string()))?;
        let chunk_in = fft.input_frames_next();
        let scratch_frames = fft.output_frames_max();
        let to_trim = fft.output_delay();
        Ok(Engine {
            fft,
            chunk_in,
            scratch_frames,
            input: Vec::new(),
            scratch: vec![0.0; scratch_frames],
            to_trim,
        })
    }

    fn push(&mut self, input: &[f32], output: &mut Vec<f32>) {
        self.input.extend_from_slice(input);
        let mut pos = 0;
        while self.input.len() - pos >= self.chunk_in {
            let chunk =
                InterleavedSlice::new(&self.input[pos..pos + self.chunk_in], 1, self.chunk_in)
                    .expect("mono input length matches one channel");
            let mut sink = InterleavedSlice::new_mut(&mut self.scratch, 1, self.scratch_frames)
                .expect("mono scratch length matches one channel");
            let (_, produced) = self
                .fft
                .process_into_buffer(&chunk, &mut sink, None)
                .expect("fixed input chunk matches the resampler's chunk size");
            pos += self.chunk_in;

            let trimmed = self.to_trim.min(produced);
            self.to_trim -= trimmed;
            output.extend_from_slice(&self.scratch[trimmed..produced]);
        }
        self.input.drain(..pos);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    fn sine(freq: f32, rate: u32, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|n| (2.0 * PI * freq * n as f32 / rate as f32).sin())
            .collect()
    }

    fn goertzel(samples: &[f32], rate: u32, freq: f32) -> f32 {
        let w = 2.0 * PI * freq / rate as f32;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &x in samples {
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2).sqrt()
    }

    #[test]
    fn preserves_tone_from_44100_to_48000() {
        let input = sine(1000.0, 44_100, 22_050);
        let mut resampler = StreamResampler::new(44_100, 48_000).unwrap();
        let mut out = Vec::new();
        resampler.push(&input, &mut out);

        let tone = goertzel(&out, 48_000, 1000.0);
        for other in [500.0, 2000.0, 4000.0] {
            assert!(
                tone > 4.0 * goertzel(&out, 48_000, other),
                "1 kHz should dominate over {other} Hz"
            );
        }

        let expected = (input.len() as u64 * 48_000 / 44_100) as usize;
        assert!(
            expected.abs_diff(out.len()) <= CHUNK_FRAMES,
            "expected ~{expected} frames, got {}",
            out.len()
        );
    }

    #[test]
    fn equal_rates_pass_through_exactly() {
        let input = sine(1000.0, 48_000, 4_800);
        let mut resampler = StreamResampler::new(48_000, 48_000).unwrap();
        let mut out = Vec::new();
        resampler.push(&input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn chunking_does_not_change_output() {
        let input = sine(1000.0, 44_100, 22_050);
        let run = |chunk: usize| {
            let mut resampler = StreamResampler::new(44_100, 48_000).unwrap();
            let mut out = Vec::new();
            for slice in input.chunks(chunk) {
                resampler.push(slice, &mut out);
            }
            out
        };
        let one = run(1);
        assert_eq!(one, run(480));
        assert_eq!(one, run(4096));
    }

    #[test]
    fn rate_change_discards_queued_input() {
        let mut resampler = StreamResampler::new(44_100, 48_000).unwrap();
        let mut out = Vec::new();

        let tone_a = sine(1000.0, 44_100, 13_230);
        resampler.push(&tone_a, &mut out);
        let boundary = out.len();

        resampler.set_source_rate(32_000).unwrap();
        let tone_b = sine(3000.0, 32_000, 16_000);
        resampler.push(&tone_b, &mut out);

        let tail = &out[boundary..];
        let b_mag = goertzel(tail, 48_000, 3000.0);
        let a_mag = goertzel(tail, 48_000, 1000.0);
        assert!(
            b_mag > 10.0 * a_mag,
            "tone A leaked through the rate change: a={a_mag}, b={b_mag}"
        );

        let mut fresh = StreamResampler::new(32_000, 48_000).unwrap();
        let mut fresh_out = Vec::new();
        fresh.push(&tone_b, &mut fresh_out);
        assert_eq!(
            tail, fresh_out,
            "a rate change must behave as a fresh engine"
        );
    }
}
