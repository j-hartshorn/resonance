const MAGIC: &[u8; 4] = b"RSC1";
const HEADER_LEN: usize = 7;
const MAX_MESSAGE_LEN: usize = 64;
const INITIAL_STATE: u8 = 0x01;
const MUTE_STATE: u8 = 0x02;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Message {
    InitialState { seat: u8, muted: bool },
    MuteState { muted: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Error;

pub(super) fn encode(message: Message) -> Result<Vec<u8>, Error> {
    let (message_type, payload) = match message {
        Message::InitialState { seat, muted } if seat <= 1 => {
            (INITIAL_STATE, vec![seat, u8::from(muted)])
        }
        Message::InitialState { .. } => return Err(Error),
        Message::MuteState { muted } => (MUTE_STATE, vec![u8::from(muted)]),
    };
    let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len());
    bytes.extend_from_slice(MAGIC);
    bytes.push(message_type);
    bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    bytes.extend_from_slice(&payload);
    Ok(bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Result<Message, Error> {
    if !(HEADER_LEN..=MAX_MESSAGE_LEN).contains(&bytes.len()) || &bytes[..4] != MAGIC {
        return Err(Error);
    }
    let payload_len = u16::from_be_bytes([bytes[5], bytes[6]]) as usize;
    if bytes.len() != HEADER_LEN + payload_len {
        return Err(Error);
    }
    let payload = &bytes[HEADER_LEN..];
    match (bytes[4], payload) {
        (INITIAL_STATE, [seat @ 0..=1, muted]) => Ok(Message::InitialState {
            seat: *seat,
            muted: decode_bool(*muted)?,
        }),
        (MUTE_STATE, [muted]) => Ok(Message::MuteState {
            muted: decode_bool(*muted)?,
        }),
        _ => Err(Error),
    }
}

fn decode_bool(value: u8) -> Result<bool, Error> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_vectors_are_byte_exact() {
        let initial = encode(Message::InitialState {
            seat: 0,
            muted: false,
        })
        .unwrap();
        let muted = encode(Message::MuteState { muted: true }).unwrap();

        assert_eq!(initial, hex("525343310100020000"));
        assert_eq!(muted, hex("5253433102000101"));
        assert_eq!(
            decode(&initial),
            Ok(Message::InitialState {
                seat: 0,
                muted: false,
            })
        );
        assert_eq!(decode(&muted), Ok(Message::MuteState { muted: true }));
    }

    #[test]
    fn valid_role_states_and_boolean_values_round_trip() {
        for message in [
            Message::InitialState {
                seat: 0,
                muted: true,
            },
            Message::InitialState {
                seat: 1,
                muted: false,
            },
            Message::MuteState { muted: false },
            Message::MuteState { muted: true },
        ] {
            let encoded = encode(message).unwrap();
            assert!(encoded.len() <= MAX_MESSAGE_LEN);
            assert_eq!(decode(&encoded), Ok(message));
        }
    }

    #[test]
    fn malformed_and_oversized_messages_are_rejected() {
        let corpus = [
            Vec::new(),
            hex("525343"),
            hex("005343310100020000"),
            hex("52534331ff0000"),
            hex("5253433101000100"),
            hex("52534331010003000000"),
            hex("52534331010002000000"),
            hex("525343310100020200"),
            hex("525343310100020002"),
            hex("52534331020000"),
            hex("525343310200020100"),
            hex("525343310200010100"),
            hex("5253433102000102"),
            vec![0; MAX_MESSAGE_LEN + 1],
        ];

        for bytes in corpus {
            assert!(decode(&bytes).is_err(), "accepted {bytes:02x?}");
        }
        assert!(
            encode(Message::InitialState {
                seat: 2,
                muted: false,
            })
            .is_err()
        );
    }

    fn hex(value: &str) -> Vec<u8> {
        value
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let pair = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(pair, 16).unwrap()
            })
            .collect()
    }
}
