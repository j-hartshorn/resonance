const VERSION: u8 = 3;
const TYPE_AUDIO: u8 = 1;
const TYPE_PING: u8 = 2;
const AUDIO_HEADER_LEN: usize = 18;
const PING_LEN: usize = 24;
const PING_MUTE_OFFSET: usize = 22;
const SEAT_UNCLAIMED: u8 = 255;
const MAX_SEAT: u8 = 5;
const MAX_OPUS_PACKET_BYTES: usize = 1_275;

#[derive(Debug, PartialEq)]
pub(crate) enum Packet {
    Audio {
        epoch: u64,
        sequence: u64,
        payload: Vec<u8>,
    },
    Ping {
        epoch: u64,
        sequence: u64,
        muted: bool,
        seat: Option<u8>,
    },
}

pub(crate) fn encode_audio(epoch: u64, sequence: u64, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(AUDIO_HEADER_LEN + payload.len());
    bytes.push(VERSION);
    bytes.push(TYPE_AUDIO);
    bytes.extend_from_slice(&epoch.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

pub(crate) fn encode_ping(epoch: u64, sequence: u64, muted: bool, seat: Option<u8>) -> Vec<u8> {
    assert!(seat.is_none_or(|s| s <= MAX_SEAT), "seat claim must be 0-5");
    let mut bytes = Vec::with_capacity(PING_LEN);
    bytes.push(VERSION);
    bytes.push(TYPE_PING);
    bytes.extend_from_slice(&epoch.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    // Bytes 18-21 are reserved; mute and seat remain at their established offsets.
    bytes.resize(PING_MUTE_OFFSET, 0);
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
    let payload = &datagram[AUDIO_HEADER_LEN..];
    if payload.is_empty() || payload.len() > MAX_OPUS_PACKET_BYTES {
        return None;
    }
    Some(Packet::Audio {
        epoch,
        sequence,
        payload: payload.to_vec(),
    })
}

fn decode_ping(datagram: &[u8]) -> Option<Packet> {
    if datagram.len() != PING_LEN {
        return None;
    }
    let epoch = u64::from_le_bytes(datagram[2..10].try_into().unwrap());
    let sequence = u64::from_le_bytes(datagram[10..18].try_into().unwrap());
    let muted = match datagram[PING_MUTE_OFFSET] {
        0 => false,
        1 => true,
        _ => return None,
    };
    let seat = match datagram[PING_MUTE_OFFSET + 1] {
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

    #[test]
    fn audio_round_trip_preserves_fields_and_payload() {
        let payload = vec![0x78, 0x01, 0xab, 0xcd];
        let bytes = encode_audio(42, 7, &payload);
        assert_eq!(
            decode(&bytes),
            Some(Packet::Audio {
                epoch: 42,
                sequence: 7,
                payload,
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
        let payload = [0x78, 0xaa];
        let bytes = encode_audio(epoch, sequence, &payload);
        assert_eq!(bytes[0], 3);
        assert_eq!(bytes[1], 1);
        assert_eq!(&bytes[2..10], &epoch.to_le_bytes());
        assert_eq!(&bytes[10..18], &sequence.to_le_bytes());
        assert_eq!(&bytes[18..], &payload);
    }

    #[test]
    fn ping_layout_matches_documented_offsets() {
        let epoch = 0x0102_0304_0506_0708;
        let sequence = 0x1112_1314_1516_1718;
        let bytes = encode_ping(epoch, sequence, true, Some(4));
        assert_eq!(bytes.len(), 24);
        assert_eq!(bytes[0], 3);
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
        assert_eq!(decode(&[3]), None);
    }

    #[test]
    fn audio_below_header_length_rejected() {
        let mut bytes = encode_audio(1, 1, &[0x78]);
        bytes.truncate(AUDIO_HEADER_LEN - 1);
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn empty_audio_payload_rejected() {
        let bytes = encode_audio(1, 1, &[]);
        assert_eq!(bytes.len(), AUDIO_HEADER_LEN);
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn maximum_opus_payload_accepted() {
        assert!(decode(&encode_audio(1, 1, &[0x78; 1_275])).is_some());
    }

    #[test]
    fn oversized_opus_payload_rejected() {
        assert_eq!(decode(&encode_audio(1, 1, &[0x78; 1_276])), None);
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
        for version in [0u8, 1, 2, 4] {
            let mut bytes = encode_audio(1, 1, &[0x78]);
            bytes[0] = version;
            assert_eq!(decode(&bytes), None);
        }
    }

    #[test]
    fn unknown_type_rejected() {
        let mut bytes = encode_audio(1, 1, &[0x78]);
        bytes[1] = 3;
        assert_eq!(decode(&bytes), None);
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
    fn v2_datagrams_of_both_types_rejected() {
        let mut ping = encode_ping(1, 1, false, Some(2));
        ping[0] = 2;
        assert_eq!(decode(&ping), None, "a v2 ping never decodes");

        let mut audio = Vec::new();
        audio.push(2);
        audio.push(TYPE_AUDIO);
        audio.extend_from_slice(&1u64.to_le_bytes());
        audio.extend_from_slice(&1u64.to_le_bytes());
        audio.extend_from_slice(&48_000u32.to_le_bytes());
        audio.extend_from_slice(&0.5f32.to_le_bytes());
        assert_eq!(decode(&audio), None, "a v2 audio datagram never decodes");
    }

    #[test]
    #[should_panic(expected = "seat claim")]
    fn encode_ping_rejects_out_of_range_seat() {
        let _ = encode_ping(1, 1, false, Some(6));
    }
}
