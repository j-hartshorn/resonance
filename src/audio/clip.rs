use std::io::{BufReader, Read, Seek};
use std::path::Path;

use hound::{SampleFormat, WavReader, WavSpec};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};

const RESAMPLE_CHUNK_FRAMES: usize = 1024;

// Bound pathological reduced blocks before Rubato allocates its FFT buffers.
const MAX_RESAMPLE_FFT_FRAMES: usize = 1 << 20;
pub(crate) const MAX_AMPLITUDE: f32 = 4.0;

#[derive(Debug)]
pub(crate) enum ClipError {
    Read(std::io::Error),
    Decode(String),
    Unsupported(String),
    Empty,
    Prepare(String),
}

impl ClipError {
    pub(crate) fn message(&self, path: &Path) -> String {
        let name = path.to_string_lossy();
        match self {
            ClipError::Read(err) => format!("Could not read input file '{name}': {err}."),
            ClipError::Decode(err) => format!("Could not decode input file '{name}': {err}."),
            ClipError::Unsupported(reason) => {
                format!("Input file '{name}' is unsupported: {reason}.")
            }
            ClipError::Empty => format!("Input file '{name}' contains no audio frames."),
            ClipError::Prepare(err) => {
                format!("Could not prepare input file '{name}' for output: {err}.")
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct PreparedClip {
    samples: Vec<f32>,
    channels: u16,
    #[cfg(test)]
    sample_rate: u32,
}

impl PreparedClip {
    pub(crate) fn from_path(path: &Path, target_rate: u32) -> Result<PreparedClip, ClipError> {
        let file = std::fs::File::open(path).map_err(ClipError::Read)?;
        PreparedClip::from_reader(BufReader::new(file), target_rate)
    }

    pub(crate) fn from_reader<R: Read + Seek>(
        reader: R,
        target_rate: u32,
    ) -> Result<PreparedClip, ClipError> {
        let mut wav = WavReader::new(reader).map_err(map_hound)?;
        let spec = wav.spec();
        if spec.channels > 2 {
            return Err(ClipError::Unsupported(format!(
                "{} channels; only mono and stereo are supported",
                spec.channels
            )));
        }
        let accepted_bits = match spec.sample_format {
            SampleFormat::Int => matches!(spec.bits_per_sample, 8 | 16 | 24 | 32),
            SampleFormat::Float => spec.bits_per_sample == 32,
        };
        if !accepted_bits {
            return Err(ClipError::Unsupported(format!(
                "{}-bit samples are not supported",
                spec.bits_per_sample
            )));
        }
        if spec.sample_rate == 0 {
            return Err(ClipError::Decode("the sample rate is zero".to_string()));
        }
        if wav.len() == 0 {
            return Err(ClipError::Empty);
        }
        let samples = decode(&mut wav, spec)?;
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(ClipError::Decode(
                "the file contains a non-finite sample".to_string(),
            ));
        }
        // Bounded input keeps the resampler's FFT finite; unbounded floats make it panic.
        if samples.iter().any(|sample| sample.abs() > MAX_AMPLITUDE) {
            return Err(ClipError::Decode(format!(
                "the file contains a sample beyond {MAX_AMPLITUDE:.0} times full scale"
            )));
        }
        let channels = spec.channels;
        let samples = if spec.sample_rate == target_rate {
            samples
        } else {
            resample(&samples, channels, spec.sample_rate, target_rate)?
        };
        Ok(PreparedClip {
            samples,
            channels,
            #[cfg(test)]
            sample_rate: target_rate,
        })
    }

    #[cfg(test)]
    pub(crate) fn samples(&self) -> &[f32] {
        &self.samples
    }

    pub(crate) fn into_samples(self) -> Vec<f32> {
        self.samples
    }

    pub(crate) fn channels(&self) -> u16 {
        self.channels
    }

    #[cfg(test)]
    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    #[cfg(test)]
    pub(crate) fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }
}

fn decode<R: Read>(wav: &mut WavReader<R>, spec: WavSpec) -> Result<Vec<f32>, ClipError> {
    match spec.sample_format {
        SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            wav.samples::<i32>()
                .map(|sample| sample.map(|value| value as f32 / scale).map_err(map_hound))
                .collect()
        }
        SampleFormat::Float => wav
            .samples::<f32>()
            .map(|sample| sample.map_err(map_hound))
            .collect(),
    }
}

fn resample(
    samples: &[f32],
    channels: u16,
    source_rate: u32,
    target_rate: u32,
) -> Result<Vec<f32>, ClipError> {
    let channels = channels as usize;
    let input_frames = samples.len() / channels;

    let divisor = gcd(source_rate, target_rate);
    let min_chunk_in = (source_rate / divisor) as usize;
    let min_chunk_out = (target_rate / divisor) as usize;
    if min_chunk_in > MAX_RESAMPLE_FFT_FRAMES || min_chunk_out > MAX_RESAMPLE_FFT_FRAMES {
        return Err(ClipError::Prepare(format!(
            "resampling {source_rate} Hz to {target_rate} Hz needs an unsupported block size"
        )));
    }
    // Short clips use one reduced input block instead of expanding Rubato's fixed 1,024 frames.
    let chunk_frames = input_frames.clamp(min_chunk_in, RESAMPLE_CHUNK_FRAMES.max(min_chunk_in));

    let mut resampler = Fft::<f32>::new(
        source_rate as usize,
        target_rate as usize,
        chunk_frames,
        channels,
        FixedSync::Input,
    )
    .map_err(|err| ClipError::Prepare(err.to_string()))?;

    let too_large = || ClipError::Prepare("the resampled output is too large".to_string());
    let output_delay = resampler.output_delay();
    let expected_frames =
        usize::try_from((input_frames as u128 * target_rate as u128).div_ceil(source_rate as u128))
            .map_err(|_| too_large())?;
    let needed_frames = output_delay
        .checked_add(expected_frames)
        .ok_or_else(too_large)?;
    let capacity_frames = needed_frames
        .checked_add(resampler.output_frames_max())
        .ok_or_else(too_large)?;
    let output_len = capacity_frames
        .checked_mul(channels)
        .ok_or_else(too_large)?;

    let input = InterleavedSlice::new(samples, channels, input_frames)
        .expect("interleaved input length matches channel count");
    let mut output: Vec<f32> = Vec::new();
    output
        .try_reserve_exact(output_len)
        .map_err(|_| too_large())?;
    output.resize(output_len, 0.0);
    let mut output_buffer = InterleavedSlice::new_mut(&mut output, channels, capacity_frames)
        .expect("interleaved output length matches channel count");

    let mut indexing = Indexing {
        input_offset: 0,
        output_offset: 0,
        active_channels_mask: None,
        partial_len: None,
    };
    let mut input_pos = 0;
    let mut output_pos = 0;
    // Rubato 4.0 process_all mistrims delay for both short and long clips.
    while output_pos < needed_frames {
        let remaining = input_frames - input_pos;
        let chunk = resampler.input_frames_next();
        indexing.output_offset = output_pos;
        let produced = if remaining >= chunk {
            indexing.input_offset = input_pos;
            indexing.partial_len = None;
            let (consumed, produced) = resampler
                .process_into_buffer(&input, &mut output_buffer, Some(&indexing))
                .map_err(|err| ClipError::Prepare(err.to_string()))?;
            input_pos += consumed;
            produced
        } else {
            indexing.input_offset = if remaining > 0 { input_pos } else { 0 };
            indexing.partial_len = Some(remaining);
            let (_consumed, produced) = resampler
                .process_into_buffer(&input, &mut output_buffer, Some(&indexing))
                .map_err(|err| ClipError::Prepare(err.to_string()))?;
            input_pos = input_frames;
            produced
        };
        output_pos += produced;
    }

    output.truncate(needed_frames * channels);
    output.drain(..output_delay * channels);
    Ok(output)
}

fn gcd(a: u32, b: u32) -> u32 {
    let mut a = a;
    let mut b = b;
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn map_hound(err: hound::Error) -> ClipError {
    match err {
        hound::Error::IoError(inner) if inner.to_string() == "Failed to read enough bytes." => {
            ClipError::Decode(inner.to_string())
        }
        hound::Error::IoError(inner) => ClipError::Read(inner),
        hound::Error::Unsupported => {
            ClipError::Unsupported("the file uses an unsupported wave format".to_string())
        }
        hound::Error::FormatError(reason) if reason == "bits per sample is not 32" => {
            ClipError::Unsupported(reason.to_string())
        }
        other => ClipError::Decode(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{ClipError, PreparedClip};
    use std::io::Cursor;
    use std::path::Path;

    const PCM_SUBTYPE: [u8; 16] = [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];

    fn int_wav(channels: u16, sample_rate: u32, bits: u16, samples: &[i32]) -> Vec<u8> {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: bits,
            sample_format: hound::SampleFormat::Int,
        };
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for &sample in samples {
                writer.write_sample(sample).unwrap();
            }
            writer.finalize().unwrap();
        }
        cursor.into_inner()
    }

    fn float_wav(channels: u16, sample_rate: u32, samples: &[f32]) -> Vec<u8> {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for &sample in samples {
                writer.write_sample(sample).unwrap();
            }
            writer.finalize().unwrap();
        }
        cursor.into_inner()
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

    fn fmt_basic(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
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

    fn estimate_frequency(samples: &[f32], rate: u32) -> f32 {
        let crossings = samples
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        crossings as f32 / (samples.len() as f32 / rate as f32)
    }

    fn peak_index(samples: &[f32]) -> usize {
        samples
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().partial_cmp(&b.abs()).unwrap())
            .map(|(index, _)| index)
            .unwrap()
    }

    fn max_abs(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0f32, |acc, sample| acc.max(sample.abs()))
    }

    #[test]
    fn pcm_8_bit_decodes_to_normalised_f32() {
        let clip =
            PreparedClip::from_reader(Cursor::new(int_wav(1, 8000, 8, &[64, -128])), 8000).unwrap();
        assert_eq!(clip.channels(), 1);
        assert_eq!(clip.samples(), &[0.5, -1.0]);
    }

    #[test]
    fn pcm_16_bit_decodes_to_normalised_f32() {
        let clip =
            PreparedClip::from_reader(Cursor::new(int_wav(1, 8000, 16, &[16384, -32768])), 8000)
                .unwrap();
        assert_eq!(clip.samples(), &[0.5, -1.0]);
    }

    #[test]
    fn pcm_24_bit_decodes_to_normalised_f32() {
        let clip = PreparedClip::from_reader(
            Cursor::new(int_wav(1, 8000, 24, &[4_194_304, -8_388_608])),
            8000,
        )
        .unwrap();
        assert_eq!(clip.samples(), &[0.5, -1.0]);
    }

    #[test]
    fn pcm_32_bit_decodes_to_normalised_f32() {
        let clip = PreparedClip::from_reader(
            Cursor::new(int_wav(1, 8000, 32, &[1_073_741_824, -2_147_483_648])),
            8000,
        )
        .unwrap();
        assert_eq!(clip.samples(), &[0.5, -1.0]);
    }

    #[test]
    fn float_32_decodes_preserving_values() {
        let clip =
            PreparedClip::from_reader(Cursor::new(float_wav(1, 8000, &[0.25, -0.5, 1.0])), 8000)
                .unwrap();
        assert_eq!(clip.samples(), &[0.25, -0.5, 1.0]);
    }

    #[test]
    fn extensible_header_pcm_16_decodes_and_preserves_interleaving() {
        let mut fmt = fmt_basic(0xfffe, 2, 44_100, 16);
        fmt.extend_from_slice(&22u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        fmt.extend_from_slice(&0u32.to_le_bytes());
        fmt.extend_from_slice(&PCM_SUBTYPE);
        let mut data = Vec::new();
        for sample in [16384i16, -16384, 8192, -8192] {
            data.extend_from_slice(&sample.to_le_bytes());
        }
        let clip =
            PreparedClip::from_reader(Cursor::new(wav_with_fmt(&fmt, &data)), 44_100).unwrap();
        assert_eq!(clip.channels(), 2);
        assert_eq!(clip.samples(), &[0.5, -0.5, 0.25, -0.25]);
    }

    #[test]
    fn stereo_interleaving_preserved() {
        let clip = PreparedClip::from_reader(
            Cursor::new(int_wav(2, 8000, 16, &[16384, -16384, 8192, -8192])),
            8000,
        )
        .unwrap();
        assert_eq!(clip.channels(), 2);
        assert_eq!(clip.frames(), 2);
        assert_eq!(clip.samples(), &[0.5, -0.5, 0.25, -0.25]);
    }

    #[test]
    fn malformed_input_is_decode_error() {
        let err = PreparedClip::from_reader(Cursor::new(b"not a wav".to_vec()), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Could not decode input file 'clip.wav': "));
        assert!(message.ends_with('.'));
    }

    #[test]
    fn empty_input_is_empty_error() {
        let err =
            PreparedClip::from_reader(Cursor::new(int_wav(1, 8000, 16, &[])), 8000).unwrap_err();
        assert_eq!(
            err.message(Path::new("clip.wav")),
            "Input file 'clip.wav' contains no audio frames."
        );
    }

    #[test]
    fn non_finite_sample_is_rejected() {
        let err =
            PreparedClip::from_reader(Cursor::new(float_wav(1, 8000, &[0.1, f32::NAN, 0.2])), 8000)
                .unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Could not decode input file 'clip.wav': "));
    }

    #[test]
    fn absurd_amplitude_is_rejected_before_resampling() {
        let samples = vec![3.0e38f32; 4410];
        let err = PreparedClip::from_reader(Cursor::new(float_wav(1, 44_100, &samples)), 48_000)
            .unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Could not decode input file 'clip.wav': "));
    }

    #[test]
    fn absurd_amplitude_is_rejected_at_a_matching_rate() {
        let err =
            PreparedClip::from_reader(Cursor::new(float_wav(1, 48_000, &[0.1, 3.0e38])), 48_000)
                .unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Could not decode input file 'clip.wav': "));
    }

    #[test]
    fn a_hot_but_plausible_float_survives_decode_and_resample() {
        let samples = vec![4.0f32; 4410];
        let clip =
            PreparedClip::from_reader(Cursor::new(float_wav(1, 44_100, &samples)), 48_000).unwrap();
        assert!(clip.samples().iter().all(|s| s.is_finite()));
    }

    #[test]
    fn zero_channel_input_is_rejected() {
        let bytes = wav_with_fmt(&fmt_basic(1, 0, 8000, 16), &[]);
        let err = PreparedClip::from_reader(Cursor::new(bytes), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Could not decode input file 'clip.wav': "));
    }

    #[test]
    fn unsupported_codec_is_unsupported_error() {
        let bytes = wav_with_fmt(&fmt_basic(2, 1, 8000, 16), &[0, 0]);
        let err = PreparedClip::from_reader(Cursor::new(bytes), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Input file 'clip.wav' is unsupported: "));
        assert!(message.ends_with('.'));
    }

    #[test]
    fn unsupported_bit_depth_is_unsupported_error() {
        let bytes = wav_with_fmt(&fmt_basic(1, 1, 8000, 64), &[0; 8]);
        let err = PreparedClip::from_reader(Cursor::new(bytes), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Input file 'clip.wav' is unsupported: "));
        assert!(message.contains("64"));
    }

    #[test]
    fn more_than_stereo_is_unsupported_error() {
        let err =
            PreparedClip::from_reader(Cursor::new(int_wav(3, 8000, 16, &[0, 0, 0, 0, 0, 0])), 8000)
                .unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(message.starts_with("Input file 'clip.wav' is unsupported: "));
        assert!(message.contains("channel"));
    }

    #[test]
    fn missing_file_is_read_error() {
        let err =
            PreparedClip::from_path(Path::new("/no/such/resonance-clip.wav"), 8000).unwrap_err();
        let message = err.message(Path::new("/no/such/resonance-clip.wav"));
        assert!(message.starts_with("Could not read input file '/no/such/resonance-clip.wav': "));
        assert!(message.ends_with('.'));
    }

    #[test]
    fn same_rate_preserves_samples_bit_exactly() {
        let clip = PreparedClip::from_reader(
            Cursor::new(int_wav(1, 8000, 16, &[16384, -32768, 8192, -16384])),
            8000,
        )
        .unwrap();
        assert_eq!(clip.sample_rate(), 8000);
        assert_eq!(clip.samples(), &[0.5, -1.0, 0.25, -0.5]);
    }

    #[test]
    fn mismatched_rate_produces_exact_frame_count() {
        let input_frames = 1000usize;
        let samples: Vec<i32> = (0..input_frames).map(|_| 0).collect();
        let clip = PreparedClip::from_reader(Cursor::new(int_wav(1, 44_100, 16, &samples)), 48_000)
            .unwrap();
        let expected = ((48_000.0 / 44_100.0) * input_frames as f64).ceil() as usize;
        assert_eq!(clip.sample_rate(), 48_000);
        assert_eq!(clip.frames(), expected);
    }

    #[test]
    fn one_hz_single_frame_upsamples_to_exact_target_frames() {
        let clip = PreparedClip::from_reader(Cursor::new(float_wav(1, 1, &[0.5])), 48_000).unwrap();
        assert_eq!(clip.sample_rate(), 48_000);
        assert_eq!(clip.frames(), 48_000);
    }

    #[test]
    fn pathological_rate_pair_is_rejected_before_construction() {
        let err = PreparedClip::from_reader(
            Cursor::new(int_wav(1, 5_000_011, 16, &[0, 0, 0, 0])),
            48_000,
        )
        .unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(
            message.starts_with("Could not prepare input file 'clip.wav' for output: "),
            "got: {message}"
        );
        assert!(message.ends_with('.'));
    }

    #[test]
    fn into_samples_yields_decoded_buffer() {
        let clip =
            PreparedClip::from_reader(Cursor::new(int_wav(1, 8000, 16, &[16384, -32768])), 8000)
                .unwrap();
        assert_eq!(clip.into_samples(), vec![0.5, -1.0]);
    }

    #[test]
    fn resampled_impulse_below_chunk_keeps_content_position() {
        let source_rate = 44_100u32;
        let target_rate = 48_000u32;
        let input_frames = 500usize;
        let impulse_frame = 400usize;
        let mut samples = vec![0.0f32; input_frames];
        samples[impulse_frame] = 1.0;
        let clip = PreparedClip::from_reader(
            Cursor::new(float_wav(1, source_rate, &samples)),
            target_rate,
        )
        .unwrap();
        let expected =
            (impulse_frame as f64 * target_rate as f64 / source_rate as f64).round() as usize;
        let peak = peak_index(clip.samples());
        assert!(
            peak.abs_diff(expected) <= 5,
            "impulse peak at frame {peak}, expected near {expected}"
        );
        assert!(
            max_abs(clip.samples()) > 0.3,
            "impulse peak amplitude too small: {}",
            max_abs(clip.samples())
        );
    }

    #[test]
    fn resampled_impulse_above_chunk_keeps_content_position() {
        let source_rate = 44_100u32;
        let target_rate = 48_000u32;
        let input_frames = 3000usize;
        let impulse_frame = 400usize;
        let mut samples = vec![0.0f32; input_frames];
        samples[impulse_frame] = 1.0;
        let clip = PreparedClip::from_reader(
            Cursor::new(float_wav(1, source_rate, &samples)),
            target_rate,
        )
        .unwrap();
        let expected =
            (impulse_frame as f64 * target_rate as f64 / source_rate as f64).round() as usize;
        let peak = peak_index(clip.samples());
        assert!(
            peak.abs_diff(expected) <= 5,
            "impulse peak at frame {peak}, expected near {expected}"
        );
        assert!(
            max_abs(clip.samples()) > 0.3,
            "impulse peak amplitude too small: {}",
            max_abs(clip.samples())
        );
    }

    #[test]
    fn truncated_header_is_decode_error() {
        let mut bytes = int_wav(1, 8000, 16, &[0, 0]);
        bytes.truncate(20);
        let err = PreparedClip::from_reader(Cursor::new(bytes), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(
            message.starts_with("Could not decode input file 'clip.wav': "),
            "got: {message}"
        );
    }

    #[test]
    fn truncated_data_is_decode_error() {
        let mut bytes = float_wav(1, 8000, &[0.1, 0.2, 0.3, 0.4]);
        bytes.truncate(bytes.len() - 6);
        let err = PreparedClip::from_reader(Cursor::new(bytes), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(
            message.starts_with("Could not decode input file 'clip.wav': "),
            "got: {message}"
        );
    }

    #[test]
    fn float64_is_unsupported_error() {
        let bytes = wav_with_fmt(&fmt_basic(3, 1, 8000, 64), &[]);
        let err = PreparedClip::from_reader(Cursor::new(bytes), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(
            message.starts_with("Input file 'clip.wav' is unsupported: "),
            "got: {message}"
        );
        assert!(message.ends_with('.'));
    }

    #[test]
    fn zero_sample_rate_is_rejected() {
        let bytes = wav_with_fmt(&fmt_basic(1, 1, 0, 16), &[0, 0]);
        let err = PreparedClip::from_reader(Cursor::new(bytes), 8000).unwrap_err();
        let message = err.message(Path::new("clip.wav"));
        assert!(
            message.starts_with("Could not decode input file 'clip.wav': "),
            "got: {message}"
        );
    }

    #[test]
    fn prepare_error_renders_stable_message() {
        let err = ClipError::Prepare("resampler init failed".to_string());
        assert_eq!(
            err.message(Path::new("clip.wav")),
            "Could not prepare input file 'clip.wav' for output: resampler init failed."
        );
    }

    #[test]
    fn resampled_sine_frequency_stays_within_one_percent() {
        let source_rate = 44_100u32;
        let input_frames = 22_050usize;
        let samples: Vec<i32> = (0..input_frames)
            .map(|n| {
                let phase = 2.0 * std::f32::consts::PI * 1000.0 * n as f32 / source_rate as f32;
                (0.8 * phase.sin() * 32_767.0) as i32
            })
            .collect();
        let clip =
            PreparedClip::from_reader(Cursor::new(int_wav(1, source_rate, 16, &samples)), 48_000)
                .unwrap();
        let estimated = estimate_frequency(clip.samples(), 48_000);
        assert!(
            (estimated - 1000.0).abs() / 1000.0 < 0.01,
            "estimated frequency {estimated} not within 1% of 1000 Hz"
        );
    }

    #[cfg(unix)]
    #[test]
    fn message_renders_non_utf8_path_lossily() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(OsStr::from_bytes(b"cl\xffip.wav"));
        let message = ClipError::Empty.message(path);
        assert!(message.starts_with("Input file '"));
        assert!(message.ends_with("contains no audio frames."));
        assert!(message.contains('\u{fffd}'));
    }
}
