use std::path::Path;
use std::time::Duration;

use hound::WavReader;

use crate::audio::{ClipError, PreparedClip};

const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 192_000;

#[derive(Debug)]
pub(crate) enum SourceError {
    Clip(ClipError),
    NotMono(u16),
    RateOutOfRange(u32),
}

impl SourceError {
    pub(crate) fn message(&self, path: &Path) -> String {
        let name = path.to_string_lossy();
        match self {
            SourceError::Clip(err) => err.message(path),
            SourceError::NotMono(channels) => {
                format!("Source file '{name}' has {channels} channels; only mono is supported.")
            }
            SourceError::RateOutOfRange(rate) => format!(
                "Source file '{name}' is {rate} Hz; the source rate must be between \
                 {MIN_SAMPLE_RATE} and {MAX_SAMPLE_RATE} Hz."
            ),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Source {
    samples: Vec<f32>,
    rate: u32,
    cursor: usize,
}

impl Source {
    pub(crate) fn load(path: &Path) -> Result<Source, SourceError> {
        let header_rate = WavReader::open(path)
            .ok()
            .map(|reader| reader.spec().sample_rate);
        let clip = PreparedClip::from_path(path, header_rate.unwrap_or_default())
            .map_err(SourceError::Clip)?;
        let rate = header_rate.expect("header is readable when the clip decodes");
        if clip.channels() != 1 {
            return Err(SourceError::NotMono(clip.channels()));
        }
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&rate) {
            return Err(SourceError::RateOutOfRange(rate));
        }
        Ok(Source {
            samples: clip.into_samples(),
            rate,
            cursor: 0,
        })
    }

    pub(crate) fn rate(&self) -> u32 {
        self.rate
    }

    pub(crate) fn due(&mut self, elapsed: Duration) -> &[f32] {
        let target = (elapsed.as_nanos() * self.rate as u128 / 1_000_000_000) as usize;
        let target = target.min(self.samples.len());
        let start = self.cursor;
        if target > self.cursor {
            self.cursor = target;
        }
        &self.samples[start..self.cursor]
    }

    pub(crate) fn finished(&self) -> bool {
        self.cursor >= self.samples.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempWav {
        path: PathBuf,
    }

    impl Drop for TempWav {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn unique_path(suffix: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "resonance_source_{}_{n}_{suffix}.wav",
            std::process::id()
        ))
    }

    fn float_wav(channels: u16, rate: u32, samples: &[f32]) -> TempWav {
        let path = unique_path("f32");
        let spec = hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for &sample in samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        TempWav { path }
    }

    fn raw_wav(bytes: &[u8]) -> TempWav {
        let path = unique_path("raw");
        std::fs::write(&path, bytes).unwrap();
        TempWav { path }
    }

    fn fmt_chunk(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let block_align = channels * (bits / 8);
        let byte_rate = rate * block_align as u32;
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&tag.to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&byte_rate.to_le_bytes());
        fmt.extend_from_slice(&block_align.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        fmt
    }

    fn wav_with_fmt(fmt: &[u8], data: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        let riff_len = 4 + (8 + fmt.len()) + (8 + data.len());
        bytes.extend_from_slice(&(riff_len as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        bytes.extend_from_slice(fmt);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
        bytes
    }

    fn floor_samples(elapsed: Duration, rate: u32) -> usize {
        (elapsed.as_nanos() * rate as u128 / 1_000_000_000) as usize
    }

    #[test]
    fn stereo_file_rejected_with_mono_message() {
        let wav = float_wav(2, 44_100, &[0.1, 0.2, 0.3, 0.4]);
        let err = Source::load(&wav.path).unwrap_err();
        let message = err.message(&wav.path);
        assert!(message.contains("mono"), "got: {message}");
    }

    #[test]
    fn unsupported_bit_depth_rejected_via_clip_rules() {
        let wav = raw_wav(&wav_with_fmt(&fmt_chunk(3, 1, 8_000, 64), &[]));
        let err = Source::load(&wav.path).unwrap_err();
        let message = err.message(&wav.path);
        assert!(message.contains("unsupported"), "got: {message}");
    }

    #[test]
    fn over_amplitude_rejected_via_clip_rules() {
        let wav = float_wav(1, 48_000, &[0.1, 3.0e38, 0.2]);
        let err = Source::load(&wav.path).unwrap_err();
        let message = err.message(&wav.path);
        assert!(message.contains("beyond"), "got: {message}");
    }

    #[test]
    fn loads_native_rate_and_exact_sample_count() {
        let samples: Vec<f32> = (0..1000).map(|n| (n % 100) as f32 / 100.0 * 0.5).collect();
        let wav = float_wav(1, 44_100, &samples);
        let mut source = Source::load(&wav.path).unwrap();
        assert_eq!(source.rate(), 44_100);
        assert_eq!(source.due(Duration::from_secs(3600)).len(), samples.len());
    }

    #[test]
    fn rate_below_bound_rejected_naming_bounds() {
        let wav = float_wav(1, 4_000, &[0.1, 0.2, 0.3, 0.4]);
        let err = Source::load(&wav.path).unwrap_err();
        let message = err.message(&wav.path);
        assert!(message.contains("8000"), "got: {message}");
        assert!(message.contains("192000"), "got: {message}");
    }

    #[test]
    fn rate_above_bound_rejected_naming_bounds() {
        let wav = float_wav(1, 200_000, &[0.1, 0.2, 0.3, 0.4]);
        let err = Source::load(&wav.path).unwrap_err();
        let message = err.message(&wav.path);
        assert!(message.contains("8000"), "got: {message}");
        assert!(message.contains("192000"), "got: {message}");
    }

    #[test]
    fn pacing_at_44_100_tracks_floor_across_uneven_ticks() {
        let rate = 44_100u32;
        let samples: Vec<f32> = (0..rate as usize)
            .map(|n| (n % 100) as f32 / 100.0 * 0.5)
            .collect();
        let wav = float_wav(1, rate, &samples);
        let mut source = Source::load(&wav.path).unwrap();
        let mut cumulative = 0usize;
        for ms in [0u64, 3, 10, 250, 1000] {
            let elapsed = Duration::from_millis(ms);
            cumulative += source.due(elapsed).len();
            assert_eq!(cumulative, floor_samples(elapsed, rate).min(samples.len()));
        }
    }

    #[test]
    fn pacing_at_48_000_tracks_floor_across_uneven_ticks() {
        let rate = 48_000u32;
        let samples: Vec<f32> = (0..rate as usize)
            .map(|n| (n % 100) as f32 / 100.0 * 0.5)
            .collect();
        let wav = float_wav(1, rate, &samples);
        let mut source = Source::load(&wav.path).unwrap();
        let mut cumulative = 0usize;
        for ms in [0u64, 3, 10, 250, 1000] {
            let elapsed = Duration::from_millis(ms);
            cumulative += source.due(elapsed).len();
            assert_eq!(cumulative, floor_samples(elapsed, rate).min(samples.len()));
        }
    }

    #[test]
    fn finished_false_until_final_sample_then_true() {
        let wav = float_wav(
            1,
            8_000,
            &(0..10).map(|n| n as f32 * 0.05).collect::<Vec<_>>(),
        );
        let mut source = Source::load(&wav.path).unwrap();
        assert!(!source.finished());
        assert_eq!(source.due(Duration::from_nanos(1_125_000)).len(), 9);
        assert!(!source.finished());
        assert_eq!(source.due(Duration::from_nanos(1_250_000)).len(), 1);
        assert!(source.finished());
    }

    #[test]
    fn huge_elapsed_clamps_to_length() {
        let wav = float_wav(
            1,
            8_000,
            &(0..10).map(|n| n as f32 * 0.05).collect::<Vec<_>>(),
        );
        let mut source = Source::load(&wav.path).unwrap();
        assert_eq!(source.due(Duration::from_secs(3600)).len(), 10);
        assert!(source.finished());
    }

    #[test]
    fn nothing_yielded_before_pacing_begins() {
        let wav = float_wav(
            1,
            8_000,
            &(0..10).map(|n| n as f32 * 0.05).collect::<Vec<_>>(),
        );
        let mut source = Source::load(&wav.path).unwrap();
        assert!(source.due(Duration::ZERO).is_empty());
        assert!(!source.finished());
    }
}
