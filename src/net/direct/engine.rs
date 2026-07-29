use std::mem;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use str0m::change::SdpPendingOffer;
use str0m::crypto::dtls::ProtocolVersion;
use str0m::media::{Frequency, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcError};

use super::sdp::{self, ValidatedAnswer, ValidatedOffer};

const FRAME_SAMPLES: u64 = 480;

fn opus_pt() -> Pt {
    111.into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NegotiatedDtlsVersion {
    Dtls12,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EngineEvent {
    Connected {
        dtls_version: NegotiatedDtlsVersion,
    },
    Media {
        time: MediaTime,
        contiguous: bool,
        data: Arc<[u8]>,
    },
}

pub(super) struct Engine {
    rtc: Rtc,
    now: Instant,
    next_timeout: Instant,
    transmits: Vec<Transmit>,
    events: Vec<EngineEvent>,
    audio_mid: Option<Mid>,
    pending_offer: Option<SdpPendingOffer>,
    next_media_time: u64,
}

impl Engine {
    pub(super) fn new(now: Instant) -> Result<Self, RtcError> {
        let mut engine = Self {
            rtc: sdp::rtc_config().build(now),
            now,
            next_timeout: now,
            transmits: Vec::new(),
            events: Vec::new(),
            audio_mid: None,
            pending_offer: None,
            next_media_time: 0,
        };
        engine.drain()?;
        Ok(engine)
    }

    pub(super) fn add_local_candidate(&mut self, address: SocketAddr) -> Result<bool, RtcError> {
        let candidate = Candidate::host(address, "udp")?;
        self.mutate(move |rtc| Ok(rtc.add_local_candidate(candidate).is_some()))
    }

    pub(super) fn create_offer(&mut self) -> Result<String, RtcError> {
        let (offer, pending) = self.mutate(|rtc| Ok(sdp::create_offer(rtc)))?;
        self.audio_mid = Some(offer.media_lines[0].mid());
        self.pending_offer = Some(pending);
        Ok(offer.to_sdp_string())
    }

    pub(super) fn accept_offer(&mut self, offer: ValidatedOffer) -> Result<String, RtcError> {
        let audio_mid = offer.audio_mid();
        let answer = self.mutate(move |rtc| sdp::accept_offer(rtc, offer))?;
        self.audio_mid = Some(audio_mid);
        Ok(answer.to_sdp_string())
    }

    pub(super) fn accept_answer(&mut self, answer: ValidatedAnswer) -> Result<(), RtcError> {
        let pending = self
            .pending_offer
            .take()
            .ok_or(RtcError::ChangesOutOfOrder)?;
        self.mutate(move |rtc| sdp::accept_answer(rtc, pending, answer))
    }

    pub(super) fn handle_datagram(
        &mut self,
        now: Instant,
        source: SocketAddr,
        destination: SocketAddr,
        contents: &[u8],
    ) -> Result<(), RtcError> {
        let receive = Receive::new(Protocol::Udp, source, destination, contents)?;
        self.now = self.now.max(now);
        let now = self.now;
        self.mutate(move |rtc| rtc.handle_input(Input::Receive(now, receive)))
    }

    pub(super) fn handle_timeout(&mut self, now: Instant) -> Result<(), RtcError> {
        self.now = self.now.max(now);
        let now = self.now;
        self.mutate(move |rtc| rtc.handle_input(Input::Timeout(now)))
    }

    pub(super) fn write_frame(&mut self, frame: &[u8]) -> Result<(), RtcError> {
        let mid = self.audio_mid.ok_or(RtcError::NoSenderSource)?;
        let now = self.now;
        let media_time = MediaTime::new(self.next_media_time, Frequency::FORTY_EIGHT_KHZ);
        self.mutate(|rtc| {
            rtc.writer(mid).ok_or(RtcError::NoSenderSource)?.write(
                opus_pt(),
                now,
                media_time,
                frame.to_vec(),
            )
        })?;
        self.next_media_time += FRAME_SAMPLES;
        Ok(())
    }

    pub(super) fn next_timeout(&self) -> Instant {
        self.next_timeout
    }

    pub(super) fn take_transmits(&mut self) -> Vec<Transmit> {
        mem::take(&mut self.transmits)
    }

    pub(super) fn take_events(&mut self) -> Vec<EngineEvent> {
        mem::take(&mut self.events)
    }

    fn mutate<T>(
        &mut self,
        mutation: impl FnOnce(&mut Rtc) -> Result<T, RtcError>,
    ) -> Result<T, RtcError> {
        let result = mutation(&mut self.rtc);
        let drained = self.drain();
        result.and_then(|value| drained.map(|()| value))
    }

    fn drain(&mut self) -> Result<(), RtcError> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(timeout) => {
                    self.next_timeout = timeout;
                    return Ok(());
                }
                Output::Transmit(transmit) => self.transmits.push(transmit),
                Output::Event(event) => self.record_event(event),
            }
        }
    }

    fn record_event(&mut self, event: Event) {
        match event {
            Event::Connected
                if self.rtc.direct_api().dtls_protocol_version()
                    == Some(ProtocolVersion::DTLS1_2) =>
            {
                self.events.push(EngineEvent::Connected {
                    dtls_version: NegotiatedDtlsVersion::Dtls12,
                });
            }
            Event::MediaData(data) if Some(data.mid) == self.audio_mid && data.pt == opus_pt() => {
                self.events.push(EngineEvent::Media {
                    time: data.time,
                    contiguous: data.contiguous,
                    data: data.data,
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::time::Duration;

    use crate::audio::codec::Encoder as OpusEncoder;

    use super::*;

    const SAMPLE_RATE: f32 = 48_000.0;

    #[derive(Clone, Copy)]
    enum Side {
        Left,
        Right,
    }

    struct CapturedDatagram {
        contents: Vec<u8>,
    }

    struct Pair {
        left: Engine,
        right: Engine,
        left_address: SocketAddr,
        right_address: SocketAddr,
        now: Instant,
        started: Instant,
        wire: Vec<CapturedDatagram>,
        left_events: Vec<EngineEvent>,
        right_events: Vec<EngineEvent>,
    }

    impl Pair {
        fn negotiating() -> Result<Self, RtcError> {
            let now = Instant::now();
            let left_address = "127.0.0.1:41000".parse().unwrap();
            let right_address = "127.0.0.1:41001".parse().unwrap();
            let mut left = Engine::new(now)?;
            let mut right = Engine::new(now)?;
            assert!(left.add_local_candidate(left_address)?);
            assert!(right.add_local_candidate(right_address)?);

            let offer = left.create_offer()?;
            let offer = ValidatedOffer::parse(&offer).expect("local offer must validate");
            let answer = right.accept_offer(offer)?;
            let answer = ValidatedAnswer::parse(&answer).expect("local answer must validate");
            left.accept_answer(answer)?;

            Ok(Self {
                left,
                right,
                left_address,
                right_address,
                now,
                started: now,
                wire: Vec::new(),
                left_events: Vec::new(),
                right_events: Vec::new(),
            })
        }

        fn connected() -> Result<Self, RtcError> {
            let mut pair = Self::negotiating()?;
            pair.pump_until(|pair| pair.both_connected())?;
            Ok(pair)
        }

        fn both_connected(&self) -> bool {
            connected(&self.left_events) && connected(&self.right_events)
        }

        fn pump_until(&mut self, done: impl Fn(&Self) -> bool) -> Result<(), RtcError> {
            for _ in 0..10_000 {
                self.harvest_events();
                if done(self) {
                    return Ok(());
                }
                self.step()?;
                assert!(
                    self.now.duration_since(self.started) < Duration::from_secs(10),
                    "deterministic pump exceeded ten seconds"
                );
            }
            panic!("deterministic pump did not converge")
        }

        fn pump_until_error(&mut self) -> RtcError {
            for _ in 0..10_000 {
                self.harvest_events();
                match self.step() {
                    Ok(()) => {}
                    Err(error) => {
                        self.harvest_events();
                        return error;
                    }
                }
                assert!(
                    self.now.duration_since(self.started) < Duration::from_secs(10),
                    "fingerprint failure did not occur within ten seconds"
                );
            }
            panic!("expected DTLS failure")
        }

        fn step(&mut self) -> Result<(), RtcError> {
            let mut transmitted = false;
            for transmit in self.left.take_transmits() {
                transmitted = true;
                self.deliver(Side::Left, transmit)?;
            }
            for transmit in self.right.take_transmits() {
                transmitted = true;
                self.deliver(Side::Right, transmit)?;
            }
            self.harvest_events();
            if transmitted {
                return Ok(());
            }

            let deadline = self.left.next_timeout().min(self.right.next_timeout());
            self.now = deadline.max(self.now + Duration::from_millis(1));
            if self.left.next_timeout() <= self.now {
                self.left.handle_timeout(self.now)?;
            }
            if self.right.next_timeout() <= self.now {
                self.right.handle_timeout(self.now)?;
            }
            self.harvest_events();
            Ok(())
        }

        fn deliver(&mut self, from: Side, transmit: Transmit) -> Result<(), RtcError> {
            let (source, destination) = match from {
                Side::Left => (self.left_address, self.right_address),
                Side::Right => (self.right_address, self.left_address),
            };
            assert_eq!(transmit.source, source);
            assert_eq!(transmit.destination, destination);
            self.wire.push(CapturedDatagram {
                contents: transmit.contents.to_vec(),
            });
            match from {
                Side::Left => self.right.handle_datagram(
                    self.now,
                    transmit.source,
                    transmit.destination,
                    &transmit.contents,
                ),
                Side::Right => self.left.handle_datagram(
                    self.now,
                    transmit.source,
                    transmit.destination,
                    &transmit.contents,
                ),
            }
        }

        fn harvest_events(&mut self) {
            self.left_events.extend(self.left.take_events());
            self.right_events.extend(self.right.take_events());
        }

        fn discard_pending_output(&mut self) {
            self.left.take_transmits();
            self.right.take_transmits();
            self.harvest_events();
            self.wire.clear();
        }
    }

    fn connected(events: &[EngineEvent]) -> bool {
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::Connected { .. }))
    }

    fn opus_packet(frame_index: usize) -> Vec<u8> {
        let frame = (0..480)
            .map(|sample| {
                let index = frame_index * 480 + sample;
                let time = index as f32 / SAMPLE_RATE;
                0.2 * (TAU * 220.0 * time).sin() + 0.1 * (TAU * 880.0 * time).sin()
            })
            .collect::<Vec<_>>();
        OpusEncoder::new().unwrap().encode(&frame).unwrap().to_vec()
    }

    fn media(events: &[EngineEvent]) -> Vec<(MediaTime, Arc<[u8]>)> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::Media { time, data, .. } => Some((*time, data.clone())),
                _ => None,
            })
            .collect()
    }

    fn substitute_fingerprint(sdp: &str) -> String {
        let replacement = format!("a=fingerprint:sha-256 {}", ["00"; 32].join(":"));
        let mut count = 0;
        let lines = sdp
            .lines()
            .map(|line| {
                if line.starts_with("a=fingerprint:") {
                    count += 1;
                    replacement.clone()
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(count, 2, "fixture must bind both media fingerprints");
        format!("{}\r\n", lines.join("\r\n"))
    }

    #[test]
    fn two_engines_complete_sdp_ice_and_negotiated_dtls_12() {
        let pair = Pair::connected().unwrap();

        for events in [&pair.left_events, &pair.right_events] {
            assert!(events.iter().any(|event| matches!(
                event,
                EngineEvent::Connected {
                    dtls_version: NegotiatedDtlsVersion::Dtls12
                }
            )));
        }
        assert!(pair.wire.iter().any(|datagram| {
            let bytes = &datagram.contents;
            bytes.len() >= 27
                && bytes[0] == 22
                && bytes[1..3] == [0xfe, 0xfd]
                && bytes[13] == 1
                && bytes[25..27] == [0xfe, 0xfd]
        }));
    }

    #[test]
    fn reference_opus_frame_crosses_srtp_byte_identical_without_plaintext() {
        let mut pair = Pair::connected().unwrap();
        pair.discard_pending_output();
        let packet = opus_packet(0);

        pair.left.write_frame(&packet).unwrap();
        pair.pump_until(|pair| !media(&pair.right_events).is_empty())
            .unwrap();

        let received = media(&pair.right_events);
        assert_eq!(&*received[0].1, packet.as_slice());
        assert!(!pair.wire.is_empty());
        assert!(pair.wire.iter().all(|datagram| {
            !datagram
                .contents
                .windows(packet.len())
                .any(|window| window == packet)
        }));
    }

    #[test]
    fn consecutive_frames_advance_media_time_by_480_on_the_48_khz_clock() {
        let mut pair = Pair::connected().unwrap();
        pair.discard_pending_output();

        for frame_index in 0..2 {
            pair.left.write_frame(&opus_packet(frame_index)).unwrap();
            pair.pump_until(|pair| media(&pair.right_events).len() == frame_index + 1)
                .unwrap();
        }

        let received = media(&pair.right_events);
        assert_eq!(received[0].0.denom(), 48_000);
        assert_eq!(received[1].0.denom(), 48_000);
        assert_eq!(received[1].0.numer() - received[0].0.numer(), 480);
    }

    #[test]
    fn consistently_substituted_valid_fingerprint_fails_dtls() {
        let now = Instant::now();
        let left_address = "127.0.0.1:41000".parse().unwrap();
        let right_address = "127.0.0.1:41001".parse().unwrap();
        let mut left = Engine::new(now).unwrap();
        let mut right = Engine::new(now).unwrap();
        assert!(left.add_local_candidate(left_address).unwrap());
        assert!(right.add_local_candidate(right_address).unwrap());

        let offer = substitute_fingerprint(&left.create_offer().unwrap());
        let validated = ValidatedOffer::parse(&offer)
            .expect("a consistently substituted SHA-256 fingerprint remains profile-valid");
        let answer = right.accept_offer(validated).unwrap();
        left.accept_answer(ValidatedAnswer::parse(&answer).unwrap())
            .unwrap();
        let mut pair = Pair {
            left,
            right,
            left_address,
            right_address,
            now,
            started: now,
            wire: Vec::new(),
            left_events: Vec::new(),
            right_events: Vec::new(),
        };

        let error = pair.pump_until_error();
        assert!(error.to_string().contains("fingerprint"), "{error}");
        assert!(!connected(&pair.left_events));
        assert!(!connected(&pair.right_events));
    }

    #[test]
    fn every_engine_mutation_is_drained_before_the_next_mutation() {
        let mut pair = Pair::connected().unwrap();
        pair.discard_pending_output();

        let left_timeout = pair.left.next_timeout();
        pair.left.handle_timeout(left_timeout).unwrap();
        let right_timeout = pair.right.next_timeout();
        pair.right.handle_timeout(right_timeout).unwrap();

        let packet = opus_packet(0);
        pair.left.write_frame(&packet).unwrap();
        pair.left.write_frame(&packet).unwrap();
        let transmits = pair.left.take_transmits();
        assert!(!transmits.is_empty());
        for transmit in transmits {
            assert_eq!(transmit.source, pair.left_address);
            assert_eq!(transmit.destination, pair.right_address);
            pair.right
                .handle_datagram(
                    pair.now,
                    transmit.source,
                    transmit.destination,
                    &transmit.contents,
                )
                .unwrap();
        }
    }
}
