use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use opus_rs::{Application, OpusDecoder, OpusEncoder};

use crate::tuning::{OPUS_BITRATE_BPS, OPUS_COMPLEXITY};

const SAMPLE_RATE: i32 = 48_000;
const CHANNELS: usize = 1;
const ENCODE_FRAME_SAMPLES: usize = 480;
const MAX_PACKET_BYTES: usize = 1_500;
const MAX_PACKET_SAMPLES: usize = 5_760;

#[derive(Debug, PartialEq, Eq)]
pub enum CodecError {
    InvalidFrameLength { expected: usize, actual: usize },
    InvalidPacket,
    Opus(&'static str),
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::InvalidFrameLength { expected, actual } => {
                write!(formatter, "expected {expected} samples, got {actual}")
            }
            CodecError::InvalidPacket => formatter.write_str("invalid Opus packet"),
            CodecError::Opus(message) => formatter.write_str(message),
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
            .encode(frame, ENCODE_FRAME_SAMPLES, &mut self.output)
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
        let samples = packet_samples(packet)?;
        // opus-rs can panic while decoding malformed entropy payloads.
        let result = catch_unwind(AssertUnwindSafe(|| {
            self.opus
                .decode(packet, samples, &mut self.output[..samples])
        }));
        match result {
            Ok(Ok(_)) => Ok(&self.output[..samples]),
            Ok(Err(message)) => Err(CodecError::Opus(message)),
            Err(_) => {
                self.opus = new_decoder()?;
                Err(CodecError::InvalidPacket)
            }
        }
    }

    pub fn reset(&mut self) -> Result<(), CodecError> {
        self.opus = new_decoder()?;
        self.output.fill(0.0);
        Ok(())
    }
}

fn new_encoder() -> Result<OpusEncoder, CodecError> {
    let mut encoder =
        OpusEncoder::new(SAMPLE_RATE, CHANNELS, Application::Voip).map_err(CodecError::Opus)?;
    encoder.bitrate_bps = OPUS_BITRATE_BPS;
    encoder.complexity = OPUS_COMPLEXITY;
    Ok(encoder)
}

fn new_decoder() -> Result<OpusDecoder, CodecError> {
    OpusDecoder::new(SAMPLE_RATE, CHANNELS).map_err(CodecError::Opus)
}

fn packet_samples(packet: &[u8]) -> Result<usize, CodecError> {
    let toc = *packet.first().ok_or(CodecError::InvalidPacket)?;
    if (toc >> 2) & 1 != 0 {
        return Err(CodecError::InvalidPacket);
    }

    let config = toc >> 3;
    let frame_samples = match config {
        0..=11 => [480, 960, 1_920, 2_880][usize::from(config & 0x3)],
        12..=15 => [480, 960][usize::from(config & 0x1)],
        16..=31 => [120, 240, 480, 960][usize::from(config & 0x3)],
        _ => unreachable!(),
    };
    let frame_count = match toc & 0x3 {
        0 => 1,
        1 | 2 => 2,
        3 => {
            let count = usize::from(*packet.get(1).ok_or(CodecError::InvalidPacket)? & 0x3f);
            if !(1..=48).contains(&count) {
                return Err(CodecError::InvalidPacket);
            }
            count
        }
        _ => unreachable!(),
    };
    let samples = frame_count * frame_samples;
    if samples > MAX_PACKET_SAMPLES {
        return Err(CodecError::InvalidPacket);
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn speech_mix_sample(index: usize) -> f32 {
        let time = index as f32 / SAMPLE_RATE as f32;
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
    fn configured_bitrate_keeps_packets_small() {
        let (_, _, packet_sizes) = round_trip(240);
        let max = *packet_sizes.iter().max().unwrap();
        let steady = &packet_sizes[10..];
        let average = steady.iter().sum::<usize>() as f32 / steady.len() as f32;
        assert!(max <= 300, "largest packet was {max} bytes");
        assert!(
            (40.0..=80.0).contains(&average),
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
        assert!(lag.abs_diff(322) <= 48, "group delay was {lag} samples");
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
        let packet_len = opus.encode(&frame, 960, &mut packet).unwrap();

        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder.decode(&packet[..packet_len]).unwrap().to_vec();

        let mut reference = [0.0f32; 960];
        new_decoder()
            .unwrap()
            .decode(&packet[..packet_len], 960, &mut reference)
            .unwrap();
        assert_eq!(decoded, reference);
    }

    #[test]
    fn reset_matches_a_virgin_decoder() {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        for frame_index in 0..20 {
            let frame = speech_mix(frame_index * ENCODE_FRAME_SAMPLES, ENCODE_FRAME_SAMPLES);
            let packet = encoder.encode(&frame).unwrap();
            decoder.decode(packet).unwrap();
        }

        decoder.reset().unwrap();
        let frame = speech_mix(20 * ENCODE_FRAME_SAMPLES, ENCODE_FRAME_SAMPLES);
        let packet = encoder.encode(&frame).unwrap().to_vec();
        let reset_output = decoder.decode(&packet).unwrap().to_vec();
        let virgin_output = Decoder::new().unwrap().decode(&packet).unwrap().to_vec();
        assert_eq!(reset_output, virgin_output);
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
    fn parses_all_packet_frame_count_codes() {
        assert_eq!(packet_samples(&[0]), Ok(480));
        assert_eq!(packet_samples(&[1]), Ok(960));
        assert_eq!(packet_samples(&[2]), Ok(960));
        assert_eq!(packet_samples(&[3, 3]), Ok(1_440));
    }

    #[test]
    fn parses_frame_durations_for_all_32_configs() {
        #[rustfmt::skip]
        let expected = [
            480, 960, 1_920, 2_880,
            480, 960, 1_920, 2_880,
            480, 960, 1_920, 2_880,
            480, 960,
            480, 960,
            120, 240, 480, 960,
            120, 240, 480, 960,
            120, 240, 480, 960,
            120, 240, 480, 960,
        ];
        for (config, samples) in expected.into_iter().enumerate() {
            assert_eq!(
                packet_samples(&[(config as u8) << 3]),
                Ok(samples),
                "config {config}"
            );
        }
    }

    #[test]
    fn accepts_code_three_frame_count_bounds() {
        assert_eq!(packet_samples(&[0b0000_0011, 1]), Ok(480));
        let celt_2_5_ms_code_three = (16 << 3) | 3;
        assert_eq!(packet_samples(&[celt_2_5_ms_code_three, 48]), Ok(5_760));
    }

    #[test]
    fn rejects_empty_packet() {
        assert_eq!(packet_samples(&[]), Err(CodecError::InvalidPacket));
    }

    #[test]
    fn rejects_stereo_packet() {
        assert_eq!(
            packet_samples(&[0b0000_0100]),
            Err(CodecError::InvalidPacket)
        );
    }

    #[test]
    fn rejects_truncated_code_three_packet() {
        assert_eq!(
            packet_samples(&[0b0000_0011]),
            Err(CodecError::InvalidPacket)
        );
    }

    #[test]
    fn rejects_code_three_zero_frame_count() {
        assert_eq!(
            packet_samples(&[0b0000_0011, 0]),
            Err(CodecError::InvalidPacket)
        );
    }

    #[test]
    fn rejects_code_three_frame_count_above_48() {
        assert_eq!(
            packet_samples(&[0b0000_0011, 49]),
            Err(CodecError::InvalidPacket)
        );
    }

    #[test]
    fn rejects_packet_longer_than_120_ms() {
        let silk_60_ms_code_three = (3 << 3) | 3;
        assert_eq!(
            packet_samples(&[silk_60_ms_code_three, 3]),
            Err(CodecError::InvalidPacket)
        );
    }

    #[test]
    fn celt_2_5_ms_duration_is_120_samples() {
        let celt_2_5_ms = 16 << 3;
        assert_eq!(packet_samples(&[celt_2_5_ms]), Ok(120));
    }
}
