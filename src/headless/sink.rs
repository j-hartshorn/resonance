use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hound::WavWriter;

use crate::audio::playback::Renderer;

const SINK_RATE: u32 = 48_000;
const CHUNK_FRAMES: usize = 1_024;

#[derive(Debug)]
pub(crate) enum SinkError {
    Write(hound::Error, PathBuf),
}

impl SinkError {
    pub(crate) fn message(&self) -> String {
        match self {
            SinkError::Write(err, path) => {
                let name = path.to_string_lossy();
                format!("Could not write output file '{name}': {err}.")
            }
        }
    }
}

struct Output {
    writer: WavWriter<std::io::BufWriter<std::fs::File>>,
    path: PathBuf,
}

pub(crate) struct Sink {
    renderer: Renderer,
    origin: Instant,
    output: Option<Output>,
    scratch: Vec<f32>,
    cursor: u64,
}

impl Sink {
    pub(crate) fn new(
        renderer: Renderer,
        origin: Instant,
        now: Instant,
        output: Option<&Path>,
    ) -> Result<Sink, SinkError> {
        let output = match output {
            Some(path) => {
                let writer = WavWriter::create(path, spec())
                    .map_err(|err| SinkError::Write(err, path.to_path_buf()))?;
                Some(Output {
                    writer,
                    path: path.to_path_buf(),
                })
            }
            None => None,
        };
        let mut sink = Sink {
            renderer,
            origin,
            output,
            scratch: vec![0.0; CHUNK_FRAMES * 2],
            cursor: 0,
        };
        sink.emit_silence(frames_elapsed(now.saturating_duration_since(origin)))?;
        Ok(sink)
    }

    pub(crate) fn run_to(&mut self, now: Instant) -> Result<(), SinkError> {
        let budget = frames_elapsed(now.saturating_duration_since(self.origin));
        let Sink {
            renderer,
            output,
            scratch,
            cursor,
            ..
        } = self;
        while *cursor < budget {
            let frames = (budget - *cursor).min(CHUNK_FRAMES as u64) as usize;
            let buf = &mut scratch[..frames * 2];
            renderer.render_at(buf, now, Duration::ZERO);
            write_frames(output, buf)?;
            *cursor += frames as u64;
        }
        Ok(())
    }

    pub(crate) fn close(self) -> Result<(), SinkError> {
        if let Some(out) = self.output {
            out.writer
                .finalize()
                .map_err(|err| SinkError::Write(err, out.path))?;
        }
        Ok(())
    }

    fn emit_silence(&mut self, frames: u64) -> Result<(), SinkError> {
        let zeros = [0.0f32; CHUNK_FRAMES * 2];
        let mut remaining = frames;
        while remaining > 0 {
            let chunk = remaining.min(CHUNK_FRAMES as u64) as usize;
            write_frames(&mut self.output, &zeros[..chunk * 2])?;
            remaining -= chunk as u64;
        }
        self.cursor += frames;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn frames_written(&self) -> u64 {
        self.cursor
    }
}

fn spec() -> hound::WavSpec {
    hound::WavSpec {
        channels: 2,
        sample_rate: SINK_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    }
}

fn write_frames(output: &mut Option<Output>, samples: &[f32]) -> Result<(), SinkError> {
    if let Some(out) = output.as_mut() {
        for &sample in samples {
            out.writer
                .write_sample(sample)
                .map_err(|err| SinkError::Write(err, out.path.clone()))?;
        }
    }
    Ok(())
}

fn frames_elapsed(elapsed: Duration) -> u64 {
    (elapsed.as_nanos() * SINK_RATE as u128 / 1_000_000_000) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::playback::{LiveCore, live_core};
    use crate::tuning::samples_at_rate;
    use ringbuf::traits::Producer;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PLAYOUT_CAP: usize = 200_000;
    const TAP_CAP: usize = 4_096;

    struct TempWav {
        path: PathBuf,
    }

    impl Drop for TempWav {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn unique_path(suffix: &str) -> TempWav {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "resonance_sink_{}_{n}_{suffix}.wav",
            std::process::id()
        ));
        TempWav { path }
    }

    fn core() -> LiveCore {
        live_core(SINK_RATE, 2, PLAYOUT_CAP, TAP_CAP, TAP_CAP)
    }

    fn read_samples(path: &Path) -> Vec<f32> {
        let mut reader = hound::WavReader::open(path).unwrap();
        reader.samples::<f32>().map(|s| s.unwrap()).collect()
    }

    #[test]
    fn written_wav_has_precedent_spec() {
        let LiveCore { renderer, .. } = core();
        let out = unique_path("spec");
        let origin = Instant::now();
        let sink = Sink::new(renderer, origin, origin, Some(&out.path)).unwrap();
        sink.close().unwrap();

        let reader = hound::WavReader::open(&out.path).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 2);
        assert_eq!(spec.sample_rate, 48_000);
        assert_eq!(spec.bits_per_sample, 32);
        assert_eq!(spec.sample_format, hound::SampleFormat::Float);
    }

    #[test]
    fn tone_appears_after_prebuffer_silence() {
        let LiveCore {
            renderer,
            mut playout,
            ..
        } = core();
        let prebuffer = samples_at_rate(crate::tuning::PREBUFFER_MS, SINK_RATE);
        playout.push_slice(&vec![[0.5f32; 5]; prebuffer - 1]);
        let out = unique_path("tone");
        let origin = Instant::now();
        let mut sink = Sink::new(renderer, origin, origin, Some(&out.path)).unwrap();
        sink.run_to(origin + Duration::from_millis(50)).unwrap();
        playout.push_slice(&vec![[0.5f32; 5]; 4_800]);
        sink.run_to(origin + Duration::from_millis(100)).unwrap();
        sink.close().unwrap();

        let samples = read_samples(&out.path);
        let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
        assert!(
            left[..2_400].iter().all(|&s| s == 0.0),
            "the gate holds silence while the ring is under the prebuffer"
        );
        assert_ne!(
            left[2_400], 0.0,
            "tone begins exactly where the filled gate opens"
        );
    }

    #[test]
    fn construction_delay_maps_to_frame_index() {
        let LiveCore {
            renderer,
            mut playout,
            ..
        } = core();
        playout.push_slice(&vec![[0.5f32; 5]; 4_800]);
        let out = unique_path("delay");
        let origin = Instant::now();
        let mut sink = Sink::new(
            renderer,
            origin,
            origin + Duration::from_millis(250),
            Some(&out.path),
        )
        .unwrap();
        sink.run_to(origin + Duration::from_millis(300)).unwrap();
        sink.close().unwrap();

        let samples = read_samples(&out.path);
        assert_eq!(samples.len(), 14_400 * 2);
        assert!(
            samples[..12_000 * 2].iter().all(|&s| s == 0.0),
            "the 250 ms startup gap is pure silence"
        );
        assert_ne!(
            samples[12_000 * 2],
            0.0,
            "tone begins exactly at frame 12_000 (t * 48)"
        );
    }

    #[test]
    fn frame_budget_tracks_floor_across_uneven_ticks() {
        let LiveCore { renderer, .. } = core();
        let out = unique_path("budget");
        let origin = Instant::now();
        let mut sink = Sink::new(renderer, origin, origin, Some(&out.path)).unwrap();
        for (ms, expected) in [(3u64, 144u64), (10, 480), (250, 12_000), (1000, 48_000)] {
            sink.run_to(origin + Duration::from_millis(ms)).unwrap();
            assert_eq!(sink.frames_written(), expected, "at {ms} ms");
        }
        let frames = sink.frames_written();
        sink.close().unwrap();

        let reader = hound::WavReader::open(&out.path).unwrap();
        assert_eq!(reader.len() as u64, frames * 2);
    }

    fn drain_scenario(output: Option<&Path>) -> (u64, usize) {
        let LiveCore {
            renderer,
            mut playout,
            ..
        } = core();
        playout.push_slice(&vec![[0.5f32; 5]; 4_800]);
        let origin = Instant::now();
        let mut sink = Sink::new(renderer, origin, origin, output).unwrap();
        sink.run_to(origin + Duration::from_millis(200)).unwrap();
        let frames = sink.frames_written();
        let refill = playout.push_slice(&vec![[0.5f32; 5]; PLAYOUT_CAP + 100]);
        sink.close().unwrap();
        (frames, refill)
    }

    #[test]
    fn discard_mode_consumes_playout_like_write_mode() {
        let write = unique_path("drain_write");
        let (write_frames, write_refill) = drain_scenario(Some(&write.path));
        let (discard_frames, discard_refill) = drain_scenario(None);

        assert_eq!(write_frames, discard_frames);
        assert_eq!(write_refill, discard_refill);

        let samples = read_samples(&write.path);
        assert!(
            samples.iter().any(|&s| s.abs() > 0.01),
            "write mode consumed and wrote the tone"
        );
    }

    #[test]
    fn closed_sink_is_a_readable_finalised_wav() {
        let LiveCore {
            renderer,
            mut playout,
            ..
        } = core();
        playout.push_slice(&vec![[0.5f32; 5]; 4_800]);
        let out = unique_path("closed");
        let origin = Instant::now();
        let mut sink = Sink::new(renderer, origin, origin, Some(&out.path)).unwrap();
        sink.run_to(origin + Duration::from_millis(100)).unwrap();
        let frames = sink.frames_written();
        sink.close().unwrap();

        let reader = hound::WavReader::open(&out.path).unwrap();
        assert_eq!(reader.len() as u64, frames * 2);
    }

    #[test]
    fn create_failure_reports_the_path() {
        let LiveCore { renderer, .. } = core();
        let dir =
            std::env::temp_dir().join(format!("resonance_sink_missing_{}", std::process::id()));
        let path = dir.join("out.wav");
        let origin = Instant::now();
        let message = match Sink::new(renderer, origin, origin, Some(&path)) {
            Ok(_) => panic!("expected a create failure for a missing parent directory"),
            Err(err) => err.message(),
        };
        assert!(
            message.contains(&*path.to_string_lossy()),
            "message names the path, got: {message}"
        );
    }
}
