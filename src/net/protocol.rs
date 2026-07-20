const VERSION: u8 = 2;
const TYPE_AUDIO: u8 = 1;
const TYPE_PING: u8 = 2;
const AUDIO_HEADER_LEN: usize = 22;
const PING_LEN: usize = 24;
const SEAT_UNCLAIMED: u8 = 255;
const MAX_SEAT: u8 = 5;
pub(crate) const MIN_SAMPLE_RATE: u32 = 8_000;
pub(crate) const MAX_SAMPLE_RATE: u32 = 192_000;
const MAX_PAYLOAD_MS: u64 = 100;

#[derive(Debug, PartialEq)]
pub(crate) enum Packet {
    Audio {
        epoch: u64,
        sequence: u64,
        rate: u32,
        samples: Vec<f32>,
    },
    Ping {
        epoch: u64,
        sequence: u64,
        muted: bool,
        seat: Option<u8>,
    },
}

pub(crate) fn encode_audio(epoch: u64, sequence: u64, rate: u32, samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(AUDIO_HEADER_LEN + samples.len() * 4);
    bytes.push(VERSION);
    bytes.push(TYPE_AUDIO);
    bytes.extend_from_slice(&epoch.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    for &sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

pub(crate) fn encode_ping(epoch: u64, sequence: u64, muted: bool, seat: Option<u8>) -> Vec<u8> {
    assert!(seat.is_none_or(|s| s <= MAX_SEAT), "seat claim must be 0-5");
    let mut bytes = Vec::with_capacity(PING_LEN);
    bytes.push(VERSION);
    bytes.push(TYPE_PING);
    bytes.extend_from_slice(&epoch.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    // Bytes 18-21 are reserved so the mute flag aligns to byte 22, past audio's rate field.
    bytes.resize(AUDIO_HEADER_LEN, 0);
    bytes.push(u8::from(muted));
    bytes.push(seat.unwrap_or(SEAT_UNCLAIMED));
    bytes
}

pub(crate) fn decode(datagram: &[u8]) -> Option<Packet> {
    if datagram.len() < 2 {
        return None;
    }
    if datagram[0] != VERSION {
        return None;
    }
    match datagram[1] {
        TYPE_AUDIO => decode_audio(datagram),
        TYPE_PING => decode_ping(datagram),
        _ => None,
    }
}

fn decode_audio(datagram: &[u8]) -> Option<Packet> {
    if datagram.len() < AUDIO_HEADER_LEN {
        return None;
    }
    let epoch = u64::from_le_bytes(datagram[2..10].try_into().unwrap());
    let sequence = u64::from_le_bytes(datagram[10..18].try_into().unwrap());
    let rate = u32::from_le_bytes(datagram[18..22].try_into().unwrap());
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&rate) {
        return None;
    }
    let payload = &datagram[AUDIO_HEADER_LEN..];
    if payload.is_empty() || !payload.len().is_multiple_of(4) {
        return None;
    }
    let sample_count = payload.len() / 4;
    if sample_count as u64 * 1000 > rate as u64 * MAX_PAYLOAD_MS {
        return None;
    }
    let mut samples = Vec::with_capacity(sample_count);
    for chunk in payload.chunks_exact(4) {
        let sample = f32::from_le_bytes(chunk.try_into().unwrap());
        if !sample.is_finite() || sample.abs() > crate::audio::MAX_AMPLITUDE {
            return None;
        }
        samples.push(sample);
    }
    Some(Packet::Audio {
        epoch,
        sequence,
        rate,
        samples,
    })
}

fn decode_ping(datagram: &[u8]) -> Option<Packet> {
    if datagram.len() != PING_LEN {
        return None;
    }
    let epoch = u64::from_le_bytes(datagram[2..10].try_into().unwrap());
    let sequence = u64::from_le_bytes(datagram[10..18].try_into().unwrap());
    let muted = match datagram[AUDIO_HEADER_LEN] {
        0 => false,
        1 => true,
        _ => return None,
    };
    let seat = match datagram[AUDIO_HEADER_LEN + 1] {
        SEAT_UNCLAIMED => None,
        s if s <= MAX_SEAT => Some(s),
        _ => return None,
    };
    Some(Packet::Ping {
        epoch,
        sequence,
        muted,
        seat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::MAX_AMPLITUDE;

    fn audio_datagram(rate: u32, sample_count: usize) -> Vec<u8> {
        encode_audio(7, 3, rate, &vec![0.0; sample_count])
    }

    #[test]
    fn audio_round_trip_preserves_fields() {
        let samples = vec![0.0, 0.5, -0.5, 1.0];
        let bytes = encode_audio(42, 7, 44_100, &samples);
        assert_eq!(
            decode(&bytes),
            Some(Packet::Audio {
                epoch: 42,
                sequence: 7,
                rate: 44_100,
                samples,
            })
        );
    }

    #[test]
    fn ping_round_trip_preserves_fields() {
        for muted in [false, true] {
            for seat in [None, Some(0), Some(3), Some(5)] {
                let bytes = encode_ping(9, 4, muted, seat);
                assert_eq!(
                    decode(&bytes),
                    Some(Packet::Ping {
                        epoch: 9,
                        sequence: 4,
                        muted,
                        seat,
                    })
                );
            }
        }
    }

    #[test]
    fn audio_layout_matches_documented_offsets() {
        let epoch = 0x0102_0304_0506_0708;
        let sequence = 0x1112_1314_1516_1718;
        let rate = 48_000;
        let first = 0.25f32;
        let bytes = encode_audio(epoch, sequence, rate, &[first, -0.5]);
        assert_eq!(bytes[0], 2);
        assert_eq!(bytes[1], 1);
        assert_eq!(&bytes[2..10], &epoch.to_le_bytes());
        assert_eq!(&bytes[10..18], &sequence.to_le_bytes());
        assert_eq!(&bytes[18..22], &rate.to_le_bytes());
        assert_eq!(&bytes[22..26], &first.to_le_bytes());
    }

    #[test]
    fn ping_layout_matches_documented_offsets() {
        let epoch = 0x0102_0304_0506_0708;
        let sequence = 0x1112_1314_1516_1718;
        let bytes = encode_ping(epoch, sequence, true, Some(4));
        assert_eq!(bytes.len(), 24);
        assert_eq!(bytes[0], 2);
        assert_eq!(bytes[1], 2);
        assert_eq!(&bytes[2..10], &epoch.to_le_bytes());
        assert_eq!(&bytes[10..18], &sequence.to_le_bytes());
        assert_eq!(&bytes[18..22], &[0u8; 4]);
        assert_eq!(bytes[22], 1);
        assert_eq!(bytes[23], 4);
    }

    #[test]
    fn datagram_shorter_than_two_bytes_rejected() {
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&[1]), None);
    }

    #[test]
    fn audio_below_minimum_length_rejected() {
        let mut bytes = encode_audio(1, 1, 48_000, &[0.0]);
        bytes.truncate(21);
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn ping_below_exact_length_rejected() {
        let mut bytes = encode_ping(1, 1, false, None);
        bytes.truncate(23);
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn ping_above_exact_length_rejected() {
        let mut bytes = encode_ping(1, 1, false, None);
        bytes.push(0);
        assert_eq!(bytes.len(), 25);
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn unknown_version_rejected() {
        for version in [0u8, 1, 3] {
            let mut bytes = encode_audio(1, 1, 48_000, &[0.0]);
            bytes[0] = version;
            assert_eq!(decode(&bytes), None);
        }
    }

    #[test]
    fn unknown_type_rejected() {
        let mut bytes = encode_audio(1, 1, 48_000, &[0.0]);
        bytes[1] = 3;
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn rate_below_minimum_rejected() {
        assert_eq!(decode(&audio_datagram(7_999, 1)), None);
    }

    #[test]
    fn rate_at_minimum_accepted() {
        assert!(decode(&audio_datagram(8_000, 1)).is_some());
    }

    #[test]
    fn rate_above_maximum_rejected() {
        assert_eq!(decode(&audio_datagram(192_001, 1)), None);
    }

    #[test]
    fn rate_at_maximum_accepted() {
        assert!(decode(&audio_datagram(192_000, 1)).is_some());
    }

    #[test]
    fn empty_payload_rejected() {
        let bytes = encode_audio(1, 1, 48_000, &[]);
        assert_eq!(bytes.len(), 22);
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn payload_not_multiple_of_four_rejected() {
        let mut bytes = encode_audio(1, 1, 48_000, &[]);
        bytes.push(0);
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn payload_over_100ms_rejected() {
        assert_eq!(decode(&audio_datagram(8_000, 801)), None);
    }

    #[test]
    fn payload_at_100ms_accepted() {
        assert!(decode(&audio_datagram(8_000, 800)).is_some());
    }

    #[test]
    fn nan_sample_rejected() {
        assert_eq!(decode(&encode_audio(1, 1, 48_000, &[f32::NAN])), None);
    }

    #[test]
    fn infinite_sample_rejected() {
        assert_eq!(decode(&encode_audio(1, 1, 48_000, &[f32::INFINITY])), None);
    }

    #[test]
    fn sample_at_amplitude_bound_accepted() {
        let bytes = encode_audio(1, 1, 48_000, &[MAX_AMPLITUDE, -MAX_AMPLITUDE]);
        assert!(decode(&bytes).is_some());
    }

    #[test]
    fn sample_beyond_amplitude_bound_rejected() {
        let beyond = f32::from_bits(MAX_AMPLITUDE.to_bits() + 1);
        assert_eq!(decode(&encode_audio(1, 1, 48_000, &[beyond])), None);
    }

    #[test]
    fn ping_mute_byte_other_than_flag_rejected() {
        let mut bytes = encode_ping(1, 1, false, None);
        bytes[22] = 2;
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn ping_seat_byte_out_of_range_rejected() {
        for seat in [6u8, 100, 254] {
            let mut bytes = encode_ping(1, 1, false, None);
            bytes[23] = seat;
            assert_eq!(decode(&bytes), None, "seat {seat} is malformed");
        }
    }

    #[test]
    fn v1_datagrams_of_both_types_rejected() {
        let mut ping = encode_ping(1, 1, false, Some(2));
        ping[0] = 1;
        assert_eq!(decode(&ping), None, "a v1 ping never decodes");

        let mut audio = encode_audio(1, 1, 48_000, &[0.5]);
        audio[0] = 1;
        assert_eq!(decode(&audio), None, "a v1 audio datagram never decodes");
    }

    #[test]
    #[should_panic(expected = "seat claim")]
    fn encode_ping_rejects_out_of_range_seat() {
        let _ = encode_ping(1, 1, false, Some(6));
    }
}
