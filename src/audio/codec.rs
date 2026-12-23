use std::fmt;

use opusic_c::{
    Application, Bitrate, Channels, Decoder as OpusDecoder, Encoder as OpusEncoder, ErrorCode,
    SampleRate,
};

use crate::tuning::{OPUS_BITRATE_BPS, OPUS_COMPLEXITY};

const ENCODE_FRAME_SAMPLES: usize = 480;
const MAX_PACKET_BYTES: usize = 1_275;
const MAX_PACKET_SAMPLES: usize = 5_760;

#[derive(Debug, PartialEq, Eq)]
pub enum CodecError {
    InvalidFrameLength { expected: usize, actual: usize },
    InvalidPacket,
    Opus(ErrorCode),
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::InvalidFrameLength { expected, actual } => {
                write!(formatter, "expected {expected} samples, got {actual}")
            }
            CodecError::InvalidPacket => formatter.write_str("invalid Opus packet"),
            CodecError::Opus(error) => formatter.write_str(error.message()),
        }
    }
}

impl std::error::Error for CodecError {}

pub struct Encoder {
    opus: OpusEncoder,
    output: [u8; MAX_PACKET_BYTES],
}

impl fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Encoder").finish_non_exhaustive()
    }
}

impl Encoder {
    pub fn new() -> Result<Encoder, CodecError> {
        Ok(Encoder {
            opus: new_encoder()?,
            output: [0; MAX_PACKET_BYTES],
        })
    }

    pub fn encode(&mut self, frame: &[f32]) -> Result<&[u8], CodecError> {
        if frame.len() != ENCODE_FRAME_SAMPLES {
            return Err(CodecError::InvalidFrameLength {
                expected: ENCODE_FRAME_SAMPLES,
                actual: frame.len(),
            });
        }
        let len = self
            .opus
            .encode_float_to_slice(frame, &mut self.output)
            .map_err(CodecError::Opus)?;
        Ok(&self.output[..len])
    }
}

pub struct Decoder {
    opus: OpusDecoder,
    output: [f32; MAX_PACKET_SAMPLES],
}

impl fmt::Debug for Decoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Decoder").finish_non_exhaustive()
    }
}

impl Decoder {
    pub fn new() -> Result<Decoder, CodecError> {
        Ok(Decoder {
            opus: new_decoder()?,
            output: [0.0; MAX_PACKET_SAMPLES],
        })
    }

    pub fn decode(&mut self, packet: &[u8]) -> Result<&[f32], CodecError> {
        if packet.is_empty() {
            return Err(CodecError::InvalidPacket);
        }
        let len = self
            .opus
            .decode_float_to_slice(packet, &mut self.output, false)
            .map_err(|error| match error {
                ErrorCode::BufferTooSmall | ErrorCode::InvalidPacket => CodecError::InvalidPacket,
                error => CodecError::Opus(error),
            })?;
        Ok(&self.output[..len])
    }

    /// Invents one frame to stand in for a missing packet.
    pub fn conceal(&mut self) -> Result<&[f32], CodecError> {
        let len = self
            .opus
            .decode_float_to_slice(&[], &mut self.output[..ENCODE_FRAME_SAMPLES], false)
            .map_err(CodecError::Opus)?;
        Ok(&self.output[..len])
    }
}

fn new_encoder() -> Result<OpusEncoder, CodecError> {
    let mut encoder = OpusEncoder::new(Channels::Mono, SampleRate::Hz48000, Application::Voip)
        .map_err(CodecError::Opus)?;
    encoder
        .set_bitrate(Bitrate::Value(OPUS_BITRATE_BPS))
        .map_err(CodecError::Opus)?;
    encoder
        .set_complexity(OPUS_COMPLEXITY)
        .map_err(CodecError::Opus)?;
    Ok(encoder)
}

fn new_decoder() -> Result<OpusDecoder, CodecError> {
    OpusDecoder::new(Channels::Mono, SampleRate::Hz48000).map_err(CodecError::Opus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    const SAMPLE_RATE_HZ: usize = 48_000;

    fn speech_mix_sample(index: usize) -> f32 {
        let time = index as f32 / SAMPLE_RATE_HZ as f32;
        0.12 * (TAU * 220.0 * time).sin()
            + 0.10 * (TAU * 440.0 * time).sin()
            + 0.08 * (TAU * 1_000.0 * time).sin()
    }

    fn speech_mix(start: usize, len: usize) -> Vec<f32> {
        (start..start + len).map(speech_mix_sample).collect()
    }

    fn round_trip(frame_count: usize) -> (Vec<f32>, Vec<f32>, Vec<usize>) {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut input = Vec::with_capacity(frame_count * ENCODE_FRAME_SAMPLES);
        let mut decoded = Vec::with_capacity(frame_count * ENCODE_FRAME_SAMPLES);
        let mut packet_sizes = Vec::with_capacity(frame_count);

        for frame_index in 0..frame_count {
            let frame = speech_mix(frame_index * ENCODE_FRAME_SAMPLES, ENCODE_FRAME_SAMPLES);
            input.extend_from_slice(&frame);
            let packet = encoder.encode(&frame).unwrap();
            packet_sizes.push(packet.len());
            decoded.extend_from_slice(decoder.decode(packet).unwrap());
        }
        (input, decoded, packet_sizes)
    }

    #[test]
    fn encoder_requires_one_10_ms_frame() {
        let mut encoder = Encoder::new().unwrap();
        assert_eq!(
            encoder.encode(&[0.0; ENCODE_FRAME_SAMPLES - 1]),
            Err(CodecError::InvalidFrameLength {
                expected: ENCODE_FRAME_SAMPLES,
                actual: ENCODE_FRAME_SAMPLES - 1,
            })
        );
    }

    #[test]
    fn round_trip_preserves_speech_band_energy() {
        let (input, decoded, _) = round_trip(240);
        let warm_up = 10 * ENCODE_FRAME_SAMPLES;
        let energy = |samples: &[f32]| samples.iter().map(|sample| sample * sample).sum::<f32>();
        let ratio = energy(&decoded[warm_up..]) / energy(&input[warm_up..]);
        assert!((0.4..=1.2).contains(&ratio), "energy ratio was {ratio}");
    }

    #[test]
    fn a_concealed_frame_continues_the_sound() {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        for frame in 0..20 {
            let frame = speech_mix(frame * ENCODE_FRAME_SAMPLES, ENCODE_FRAME_SAMPLES);
            decoder.decode(encoder.encode(&frame).unwrap()).unwrap();
        }

        let concealed = decoder.conceal().unwrap();

        assert_eq!(concealed.len(), ENCODE_FRAME_SAMPLES);
        let rms = (concealed.iter().map(|s| s * s).sum::<f32>() / concealed.len() as f32).sqrt();
        assert!((0.05..0.25).contains(&rms), "concealed level was {rms}");
    }

    #[test]
    fn configured_bitrate_keeps_packets_small() {
        let (_, _, packet_sizes) = round_trip(240);
        let max = *packet_sizes.iter().max().unwrap();
        let steady = &packet_sizes[10..];
        let average = steady.iter().sum::<usize>() as f32 / steady.len() as f32;
        assert!(max <= 110, "largest packet was {max} bytes");
        assert!(
            (40.0..=65.0).contains(&average),
            "average packet was {average} bytes"
        );
    }

    #[test]
    fn hybrid_group_delay_stays_near_documented_look_ahead() {
        let (input, decoded, _) = round_trip(120);
        let warm_up = 10 * ENCODE_FRAME_SAMPLES;
        let lag = (0..=600)
            .max_by(|&left, &right| {
                correlation(&input, &decoded, warm_up, left)
                    .total_cmp(&correlation(&input, &decoded, warm_up, right))
            })
            .unwrap();
        assert!(lag.abs_diff(309) <= 48, "group delay was {lag} samples");
    }

    fn correlation(input: &[f32], output: &[f32], start: usize, lag: usize) -> f32 {
        let end = input.len().min(output.len() - lag);
        let mut dot = 0.0;
        let mut input_energy = 0.0;
        let mut output_energy = 0.0;
        for index in (start..end).step_by(4) {
            let source = input[index];
            let decoded = output[index + lag];
            dot += source * decoded;
            input_energy += source * source;
            output_energy += decoded * decoded;
        }
        dot / (input_energy * output_energy).sqrt()
    }

    #[test]
    fn decoder_uses_packet_duration() {
        let frame = speech_mix(0, 960);
        let mut opus = new_encoder().unwrap();
        let mut packet = [0; MAX_PACKET_BYTES];
        let packet_len = opus.encode_float_to_slice(&frame, &mut packet).unwrap();

        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder.decode(&packet[..packet_len]).unwrap().to_vec();

        let mut reference = [0.0f32; 960];
        let reference_len = new_decoder()
            .unwrap()
            .decode_float_to_slice(&packet[..packet_len], &mut reference, false)
            .unwrap();
        assert_eq!(reference_len, 960);
        assert_eq!(decoded, reference);
    }

    #[test]
    fn decoder_downmixes_stereo_packets() {
        let mut opus =
            OpusEncoder::new(Channels::Stereo, SampleRate::Hz48000, Application::Voip).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut packet = [0; MAX_PACKET_BYTES];
        let mut decoded = Vec::new();
        for frame_index in 0..20 {
            let interleaved: Vec<f32> = (0..ENCODE_FRAME_SAMPLES)
                .map(|n| frame_index * ENCODE_FRAME_SAMPLES + n)
                .flat_map(|index| {
                    let time = index as f32 / SAMPLE_RATE_HZ as f32;
                    [
                        0.3 * (TAU * 440.0 * time).sin(),
                        0.3 * (TAU * 1_000.0 * time).sin(),
                    ]
                })
                .collect();
            let len = opus
                .encode_float_to_slice(&interleaved, &mut packet)
                .unwrap();
            decoded.extend_from_slice(decoder.decode(&packet[..len]).unwrap());
        }

        assert_eq!(decoded.len(), 20 * ENCODE_FRAME_SAMPLES);
        let tail = &decoded[10 * ENCODE_FRAME_SAMPLES..];
        let total_energy = tail.iter().map(|sample| sample * sample).sum::<f32>();
        let rms = (total_energy / tail.len() as f32).sqrt();
        assert!(rms > 0.05, "downmix too quiet: rms {rms}");
        let full_scale = total_energy * tail.len() as f32 / 2.0;
        let left = tone_power(tail, 440.0) / full_scale;
        let right = tone_power(tail, 1_000.0) / full_scale;
        assert!(left > 0.2, "left tone missing: fraction {left}");
        assert!(right > 0.2, "right tone missing: fraction {right}");
    }

    fn tone_power(samples: &[f32], freq: f32) -> f32 {
        let mut sin_sum = 0.0f32;
        let mut cos_sum = 0.0f32;
        for (index, sample) in samples.iter().enumerate() {
            let phase = TAU * freq * index as f32 / SAMPLE_RATE_HZ as f32;
            sin_sum += sample * phase.sin();
            cos_sum += sample * phase.cos();
        }
        sin_sum * sin_sum + cos_sum * cos_sum
    }

    #[test]
    fn malformed_packets_never_panic() {
        let frame = speech_mix(0, ENCODE_FRAME_SAMPLES);
        let mut encoder = Encoder::new().unwrap();
        let valid = encoder.encode(&frame).unwrap().to_vec();
        let mut corpus: Vec<Vec<u8>> = (0..valid.len()).map(|len| valid[..len].to_vec()).collect();
        let mut random = 0x9e37_79b9_u32;
        for len in 1..=64 {
            let mut packet = Vec::with_capacity(len);
            for _ in 0..len {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                packet.push((random >> 24) as u8);
            }
            corpus.push(packet);
        }

        let mut decoder = Decoder::new().unwrap();
        for packet in corpus {
            if let Ok(samples) = decoder.decode(&packet) {
                assert!(samples.len() <= MAX_PACKET_SAMPLES);
            }
        }
    }

    #[test]
    fn corrupt_payload_is_an_invalid_packet() {
        // A code-1 TOC demands an even payload split; one trailing byte cannot satisfy it.
        assert_eq!(
            Decoder::new().unwrap().decode(&[0b0000_0001, 0xff]),
            Err(CodecError::InvalidPacket)
        );
    }

    #[test]
    fn empty_packet_is_rejected() {
        assert_eq!(
            Decoder::new().unwrap().decode(&[]),
            Err(CodecError::InvalidPacket)
        );
    }
}
