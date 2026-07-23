use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

const CHUNK_FRAMES: usize = 1024;

#[derive(Debug)]
pub(crate) struct ResampleError(#[allow(dead_code)] String);

pub(crate) struct StreamResampler {
    source_rate: u32,
    target_rate: u32,
    engine: Option<Engine>,
    frames_in: u64,
    frames_out: u64,
}

impl StreamResampler {
    pub(crate) fn new(source_rate: u32, target_rate: u32) -> Result<Self, ResampleError> {
        let engine = build_engine(source_rate, target_rate)?;
        Ok(StreamResampler {
            source_rate,
            target_rate,
            engine,
            frames_in: 0,
            frames_out: 0,
        })
    }

    pub(crate) fn push(&mut self, input: &[f32], output: &mut Vec<f32>) {
        match &mut self.engine {
            None => output.extend_from_slice(input),
            Some(engine) => {
                self.frames_in += input.len() as u64;
                let output_start = output.len();
                engine.push(input, output);
                self.frames_out += (output.len() - output_start) as u64;
            }
        }
    }

    pub(crate) fn flush(&mut self, output: &mut Vec<f32>) {
        let Some(engine) = &mut self.engine else {
            return;
        };
        let expected_total =
            (self.frames_in * u64::from(self.target_rate)).div_ceil(u64::from(self.source_rate));
        let frames_out_at_flush_start = self.frames_out;
        let output_start = output.len();

        let max_flush_chunks = 2 * (engine.fft_chunk_in.div_ceil(CHUNK_FRAMES) + 2);
        for _ in 0..max_flush_chunks {
            if self.frames_out >= expected_total {
                break;
            }
            let chunk_start = output.len();
            engine.push(&[0.0; CHUNK_FRAMES], output);
            self.frames_out += (output.len() - chunk_start) as u64;
        }
        assert!(
            self.frames_out >= expected_total,
            "resampler flush exceeded its drain bound"
        );

        let flushed_frames = (expected_total - frames_out_at_flush_start) as usize;
        output.truncate(output_start + flushed_frames);
        self.frames_out = expected_total;
    }

    pub(crate) fn set_source_rate(&mut self, rate: u32) -> Result<(), ResampleError> {
        if rate == self.source_rate {
            return Ok(());
        }
        self.source_rate = rate;
        self.engine = build_engine(rate, self.target_rate)?;
        self.frames_in = 0;
        self.frames_out = 0;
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
    fft_chunk_in: usize,
    process_chunk_in: usize,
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
        let process_chunk_in = fft.input_frames_next();
        let scratch_frames = fft.output_frames_max();
        let to_trim = fft.output_delay();
        // Rubato's internal FFT output block is 2*output_delay or 2*output_delay+1;
        // scaling the odd case by the rate ratio upper-bounds the input block.
        let fft_chunk_in =
            ((2 * to_trim as u64 + 1) * u64::from(source_rate) / u64::from(target_rate)) as usize;
        Ok(Engine {
            fft,
            fft_chunk_in,
            process_chunk_in,
            scratch_frames,
            input: Vec::new(),
            scratch: vec![0.0; scratch_frames],
            to_trim,
        })
    }

    fn push(&mut self, input: &[f32], output: &mut Vec<f32>) {
        self.input.extend_from_slice(input);
        let mut pos = 0;
        while self.input.len() - pos >= self.process_chunk_in {
            let chunk = InterleavedSlice::new(
                &self.input[pos..pos + self.process_chunk_in],
                1,
                self.process_chunk_in,
            )
            .expect("mono input length matches one channel");
            let mut sink = InterleavedSlice::new_mut(&mut self.scratch, 1, self.scratch_frames)
                .expect("mono scratch length matches one channel");
            let (_, produced) = self
                .fft
                .process_into_buffer(&chunk, &mut sink, None)
                .expect("fixed input chunk matches the resampler's chunk size");
            pos += self.process_chunk_in;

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
    fn flush_emits_the_exact_resampled_frame_count_and_preserves_tones() {
        let mut length_mismatches = Vec::new();
        for frames in [1usize, 735, 900, 1023, 1024, 2048] {
            let input = if frames == 1 {
                vec![0.5]
            } else {
                sine(1000.0, 44_100, frames)
            };
            let mut resampler = StreamResampler::new(44_100, 48_000).unwrap();
            let mut out = Vec::new();
            resampler.push(&input, &mut out);
            resampler.flush(&mut out);

            let expected = (frames as u64 * 48_000).div_ceil(44_100) as usize;
            if out.len() != expected {
                length_mismatches.push((frames, expected, out.len()));
                continue;
            }

            if frames > 1 {
                let tone = goertzel(&out, 48_000, 1000.0);
                for other in [500.0, 2000.0, 4000.0] {
                    assert!(
                        tone > 4.0 * goertzel(&out, 48_000, other),
                        "1 kHz should dominate over {other} Hz for {frames} source frames"
                    );
                }
            }
        }
        assert!(
            length_mismatches.is_empty(),
            "(source, expected, actual) mismatches: {length_mismatches:?}"
        );
    }

    #[test]
    fn flush_handles_coprime_source_and_target_rates() {
        let input = sine(1000.0, 44_101, 900);
        let mut resampler = StreamResampler::new(44_101, 48_000).unwrap();
        let mut out = Vec::new();

        resampler.push(&input, &mut out);
        resampler.flush(&mut out);

        assert_eq!(out.len(), 980);
    }

    #[test]
    fn flush_handles_an_odd_internal_output_block() {
        // 48,000 -> 8,000 has internal FFT blocks 258 -> 43 (odd output block).
        let input = sine(1000.0, 48_000, 900);
        let mut resampler = StreamResampler::new(48_000, 8_000).unwrap();
        let mut out = Vec::new();

        resampler.push(&input, &mut out);
        resampler.flush(&mut out);

        assert_eq!(out.len(), 150);
    }

    #[test]
    fn flush_preserves_the_buffered_real_tail() {
        let input = sine(1000.0, 44_100, 900);
        let mut resampler = StreamResampler::new(44_100, 48_000).unwrap();
        let mut out = Vec::new();
        resampler.push(&input, &mut out);
        resampler.flush(&mut out);

        let expected = (900u64 * 48_000).div_ceil(44_100) as usize;
        let tail = out
            .get(expected - 20..expected)
            .expect("the final real input frames emerge");
        assert!(
            tail.iter().any(|sample| sample.abs() > 1e-4),
            "the final real input frames are not replaced by silence"
        );
    }

    #[test]
    fn passthrough_flush_is_a_no_op() {
        let input = sine(1000.0, 48_000, 735);
        let mut resampler = StreamResampler::new(48_000, 48_000).unwrap();
        let mut out = Vec::new();
        resampler.push(&input, &mut out);
        let before_flush = out.clone();

        resampler.flush(&mut out);

        assert_eq!(out, before_flush);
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
