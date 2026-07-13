use std::time::Duration;

use sonora::config::{EchoCanceller, MaxProcessingRate, Pipeline};
use sonora::{AudioProcessing, Config, StreamConfig};

pub struct Processor {
    apm: AudioProcessing,
    render_frame_len: usize,
    render_channels: usize,
}

impl Processor {
    pub fn new(capture_rate: u32, render_rate: u32, render_channels: u16) -> Processor {
        let config = Config {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                multi_channel_render: render_channels > 1,
                ..Pipeline::default()
            },
            echo_canceller: Some(EchoCanceller {
                enforce_high_pass_filtering: false,
                ..EchoCanceller::default()
            }),
            ..Config::default()
        };
        let apm = AudioProcessing::builder()
            .config(config)
            .capture_config(StreamConfig::new(capture_rate, 1))
            .render_config(StreamConfig::new(render_rate, render_channels))
            .build();
        Processor {
            apm,
            render_frame_len: render_rate as usize / 100,
            render_channels: render_channels as usize,
        }
    }

    pub fn set_stream_delay(&mut self, delay: Duration) {
        let ms = ((delay.as_micros() + 500) / 1000).min(500) as i32;
        let _ = self.apm.set_stream_delay_ms(ms);
    }

    pub fn feed_render(&mut self, channels: &[&[f32]]) {
        let mut scratch: Vec<Vec<f32>> =
            vec![vec![0.0; self.render_frame_len]; self.render_channels];
        let mut dest: Vec<&mut [f32]> = scratch.iter_mut().map(|c| c.as_mut_slice()).collect();
        self.apm
            .process_render_f32(channels, &mut dest)
            .expect("render frame must match the configured 10 ms shape");
    }

    pub fn process_capture(&mut self, frame: &[f32], out: &mut [f32]) {
        let src = [frame];
        let mut dest = [out];
        self.apm
            .process_capture_f32(&src, &mut dest)
            .expect("capture frame must match the configured 10 ms shape");
    }
}

#[cfg(test)]
mod tests {
    use super::Processor;
    use std::time::Duration;

    const RATE: u32 = 48_000;
    const FRAME: usize = 480;
    // Long enough to outlast AEC3's 2 s stereo-content hysteresis and reconverge after it.
    const FRAMES_FED: usize = 600;
    const TAIL: usize = 20;
    const ECHO_DELAY: usize = FRAME;
    const ECHO_GAIN: f32 = 0.5;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32 / (1u64 << 30) as f32) - 1.0
        }
    }

    fn noise(len: usize) -> Vec<f32> {
        let mut lcg = Lcg(0x2545F4914F6CDD1D);
        (0..len).map(|_| 0.5 * lcg.next()).collect()
    }

    fn tone(freq: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| 0.5 * (std::f32::consts::TAU * freq * i as f32 / RATE as f32).sin())
            .collect()
    }

    fn delayed_echo(reference: &[f32]) -> Vec<f32> {
        let mut capture = vec![0.0f32; reference.len()];
        for n in ECHO_DELAY..reference.len() {
            capture[n] = ECHO_GAIN * reference[n - ECHO_DELAY];
        }
        capture
    }

    fn energy(samples: &[f32]) -> f64 {
        samples.iter().map(|&s| (s as f64) * (s as f64)).sum()
    }

    fn tail_energies(
        processor: &mut Processor,
        reference: impl Fn(usize) -> Vec<Vec<f32>>,
        capture: &[f32],
    ) -> (f64, f64) {
        let mut out = vec![0.0f32; FRAME];
        let mut out_energy = 0.0;
        let mut capture_energy = 0.0;
        for i in 0..FRAMES_FED {
            let render = reference(i);
            let channels: Vec<&[f32]> = render.iter().map(|c| c.as_slice()).collect();
            processor.feed_render(&channels);
            processor.set_stream_delay(Duration::from_millis(10));
            let frame = &capture[i * FRAME..(i + 1) * FRAME];
            processor.process_capture(frame, &mut out);
            if i >= FRAMES_FED - TAIL {
                out_energy += energy(&out);
                capture_energy += energy(frame);
            }
        }
        (out_energy, capture_energy)
    }

    #[test]
    fn cancels_a_delayed_mono_echo() {
        let mut processor = Processor::new(RATE, RATE, 1);
        let reference = noise(FRAMES_FED * FRAME);
        let capture = delayed_echo(&reference);
        let (out, cap) = tail_energies(
            &mut processor,
            |i| vec![reference[i * FRAME..(i + 1) * FRAME].to_vec()],
            &capture,
        );
        assert!(
            out < 0.10 * cap,
            "echo must cancel: out energy {out}, capture energy {cap}"
        );
    }

    #[test]
    fn distinct_stereo_channels_survive_to_the_canceller() {
        let mut processor = Processor::new(RATE, RATE, 2);
        let left = noise(FRAMES_FED * FRAME);
        let right: Vec<f32> = left.iter().map(|&s| -s).collect();
        let capture = delayed_echo(&left);
        let (out, cap) = tail_energies(
            &mut processor,
            |i| {
                vec![
                    left[i * FRAME..(i + 1) * FRAME].to_vec(),
                    right[i * FRAME..(i + 1) * FRAME].to_vec(),
                ]
            },
            &capture,
        );
        assert!(
            out < 0.10 * cap,
            "an anti-phase downmix cancels nothing: out energy {out}, capture energy {cap}"
        );
    }

    #[test]
    fn a_60_hz_tone_survives_without_high_pass_filtering() {
        let mut processor = Processor::new(RATE, RATE, 1);
        let capture = tone(60.0, FRAMES_FED * FRAME);
        let (out, cap) = tail_energies(&mut processor, |_| vec![vec![0.0; FRAME]], &capture);
        // AEC3 itself shaves ~12% at 60 Hz (bin 0); the enforced high-pass leaves under 1%.
        assert!(
            out >= 0.80 * cap,
            "a high-pass filter would remove 60 Hz: out energy {out}, capture energy {cap}"
        );
    }

    #[test]
    fn an_18_khz_tone_survives_full_band_processing() {
        let mut processor = Processor::new(RATE, RATE, 1);
        let capture = tone(18_000.0, FRAMES_FED * FRAME);
        let (out, cap) = tail_energies(&mut processor, |_| vec![vec![0.0; FRAME]], &capture);
        assert!(
            out >= 0.90 * cap,
            "a 32 kHz pipeline would band-limit 18 kHz away: out energy {out}, capture energy {cap}"
        );
    }
}
