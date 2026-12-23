use std::collections::VecDeque;
use std::fmt;
use std::mem;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use str0m::change::SdpPendingOffer;
use str0m::channel::{ChannelData, ChannelId};
use str0m::crypto::dtls::ProtocolVersion;
use str0m::media::{Frequency, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{
    Candidate, Event, IceConnectionState, IceCreds, Input, Output, Rtc, RtcConfig, RtcError,
};

use super::Role;
use super::control::{self, Message};
use super::diagnostic::IceState;
use super::identity::Identity;
use super::sdp::{self, ValidatedAnswer, ValidatedOffer};
use crate::audio::codec;
use crate::net::jitter::{JitterBuffer, Step};
use crate::net::peer_audio::{InboundRenderer, OutboundSender};
use crate::seat::Direction;

const FRAME_SAMPLES: u64 = 480;

fn opus_pt() -> Pt {
    111.into()
}

fn ice_state(state: IceConnectionState) -> IceState {
    match state {
        IceConnectionState::New => IceState::New,
        IceConnectionState::Checking => IceState::Checking,
        IceConnectionState::Connected => IceState::Connected,
        IceConnectionState::Completed => IceState::Completed,
        IceConnectionState::Disconnected => IceState::Disconnected,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NegotiatedDtlsVersion {
    Dtls12,
}

#[derive(Debug)]
pub(super) enum Error {
    Rtc(RtcError),
    Control,
    Audio(codec::CodecError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DatagramErrorClass {
    Discard,
    Fatal,
}

impl Error {
    pub(super) fn classify_datagram(&self) -> DatagramErrorClass {
        match self {
            Self::Rtc(RtcError::Net(_) | RtcError::Rtp(_) | RtcError::Packet(_, _, _)) => {
                DatagramErrorClass::Discard
            }
            _ => DatagramErrorClass::Fatal,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rtc(error) => error.fmt(formatter),
            Self::Control => formatter.write_str("invalid control channel state"),
            Self::Audio(error) => write!(formatter, "invalid authenticated audio: {error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<RtcError> for Error {
    fn from(error: RtcError) -> Self {
        Self::Rtc(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EngineEvent {
    DtlsConnected {
        dtls_version: NegotiatedDtlsVersion,
    },
    SecureReady {
        local_seat: u8,
        peer_seat: u8,
        peer_muted: bool,
        peer_address: SocketAddr,
    },
    PeerMuted(bool),
    Interrupted,
    Resumed,
    IceState(IceState),
    Media {
        time: MediaTime,
        data: Arc<[u8]>,
    },
    Closed,
}

pub(super) struct Engine {
    rtc: Rtc,
    role: Role,
    now: Instant,
    next_timeout: Instant,
    transmits: Vec<Transmit>,
    events: Vec<EngineEvent>,
    audio_mid: Option<Mid>,
    held: bool,
    round_trips: Option<RoundTrips>,
    last_round_trip: Instant,
    interrupted: bool,
    pending_offer: Option<SdpPendingOffer>,
    offered_control_channel: Option<ChannelId>,
    control_channel: Option<ChannelId>,
    transport_connected: bool,
    local_initial_written: bool,
    peer_initial_received: bool,
    authenticated_peer_address: Option<SocketAddr>,
    local_muted: bool,
    peer_muted: bool,
    ready: bool,
    closing: bool,
    receiving_close_notify: bool,
    closed: bool,
    outbound: OutboundSender,
    inbound: InboundRenderer,
    next_media_time: u64,
    jitter: JitterBuffer,
    next_playout: Option<Instant>,
    concealed: u64,
}

// Together these keep checking a silent path for about 10 minutes. `is` overflows past 120 retransmits.
const PATIENT_STUN_RETRANSMITS: usize = 120;
const PATIENT_STUN_INTERVAL: Duration = Duration::from_secs(5);
const ROUND_TRIP_REPORT: Duration = Duration::from_secs(1);
const INTERRUPTED_AFTER: Duration = Duration::from_secs(12);
const PLAYOUT_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Clone, Default)]
pub(super) struct EngineOptions {
    pub(super) identity: Option<Identity>,
    pub(super) reply_credentials: Option<IceCreds>,
}

impl EngineOptions {
    fn rtc_config(self) -> RtcConfig {
        let mut config = sdp::rtc_config();
        if let Some(identity) = self.identity {
            config = config.set_dtls_cert(identity.certificate());
        }
        if let Some(credentials) = self.reply_credentials {
            config = config.set_local_ice_credentials(credentials);
            config.set_max_stun_retransmits(PATIENT_STUN_RETRANSMITS);
            config.set_max_stun_rto(PATIENT_STUN_INTERVAL);
            config = config.set_stats_interval(Some(ROUND_TRIP_REPORT));
        }
        config
    }
}

// Counted per path and reset when str0m loses one, so only growth on one path confirms anything.
#[derive(Clone, Copy)]
struct RoundTrips {
    path: (SocketAddr, SocketAddr),
    count: u64,
}

enum EventEffect {
    None,
    RtcMutation(Result<(), Error>),
}

impl Engine {
    pub(super) fn new(
        now: Instant,
        role: Role,
        options: EngineOptions,
        capture_rate: u32,
        inbound: InboundRenderer,
    ) -> Result<Self, Error> {
        Self::new_recoverable(now, role, options, capture_rate, inbound).map_err(|(error, _)| error)
    }

    pub(super) fn new_recoverable(
        now: Instant,
        role: Role,
        options: EngineOptions,
        capture_rate: u32,
        inbound: InboundRenderer,
    ) -> Result<Self, (Error, Box<InboundRenderer>)> {
        Self::new_recoverable_with_initialise(
            now,
            role,
            options,
            capture_rate,
            inbound,
            Self::drain,
        )
    }

    fn new_recoverable_with_initialise(
        now: Instant,
        role: Role,
        options: EngineOptions,
        capture_rate: u32,
        mut inbound: InboundRenderer,
        initialise: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<Self, (Error, Box<InboundRenderer>)> {
        inbound.reset_for_attempt(Some(Direction::Ahead));
        // Polling starts DTLS's 40 s connection timer, so a joiner waiting for a paste is not polled.
        let held = role == Role::Joiner && options.reply_credentials.is_some();
        let mut engine = Self {
            rtc: options.rtc_config().build(now),
            role,
            now,
            next_timeout: now,
            transmits: Vec::new(),
            events: Vec::new(),
            audio_mid: None,
            held,
            round_trips: None,
            last_round_trip: now,
            interrupted: false,
            pending_offer: None,
            offered_control_channel: None,
            control_channel: None,
            transport_connected: false,
            local_initial_written: false,
            peer_initial_received: false,
            authenticated_peer_address: None,
            local_muted: false,
            peer_muted: false,
            ready: false,
            closing: false,
            receiving_close_notify: false,
            closed: false,
            outbound: OutboundSender::new(capture_rate),
            inbound,
            next_media_time: 0,
            jitter: JitterBuffer::new(now),
            next_playout: None,
            concealed: 0,
        };
        if let Err(error) = initialise(&mut engine) {
            return Err((error, Box::new(engine.into_inbound())));
        }
        Ok(engine)
    }

    pub(super) fn into_inbound(self) -> InboundRenderer {
        self.inbound
    }

    pub(super) fn add_local_candidate(&mut self, address: SocketAddr) -> Result<bool, Error> {
        let candidate =
            Candidate::host(address, "udp").map_err(|error| Error::Rtc(error.into()))?;
        self.mutate(move |rtc| Ok(rtc.add_local_candidate(candidate).is_some()))
    }

    pub(super) fn add_public_candidate(
        &mut self,
        public: SocketAddr,
        base: SocketAddr,
    ) -> Result<(), Error> {
        let candidate = Candidate::server_reflexive(public, base, "udp")
            .map_err(|error| Error::Rtc(error.into()))?;
        self.mutate(move |rtc| {
            rtc.add_local_candidate(candidate);
            Ok(())
        })
    }

    pub(super) fn create_offer(&mut self) -> Result<String, Error> {
        if self.role != Role::Joiner || self.offered_control_channel.is_some() {
            return Err(Error::Control);
        }
        let (offer, pending, channel_id) = self.mutate(|rtc| Ok(sdp::create_offer(rtc)))?;
        self.audio_mid = Some(offer.media_lines[0].mid());
        self.pending_offer = Some(pending);
        self.offered_control_channel = Some(channel_id);
        Ok(offer.to_sdp_string())
    }

    pub(super) fn accept_offer(&mut self, offer: ValidatedOffer) -> Result<String, Error> {
        if self.role != Role::Minter {
            return Err(Error::Control);
        }
        let audio_mid = offer.audio_mid();
        let answer = self.mutate(move |rtc| Ok(sdp::accept_offer(rtc, offer)?))?;
        self.audio_mid = Some(audio_mid);
        Ok(answer.to_sdp_string())
    }

    pub(super) fn accept_first_contact(
        &mut self,
        now: Instant,
        answer: ValidatedAnswer,
    ) -> Result<(), Error> {
        self.held = false;
        self.handle_timeout(now)?;
        self.accept_answer(answer)
    }

    pub(super) fn accept_answer(&mut self, answer: ValidatedAnswer) -> Result<(), Error> {
        if self.role != Role::Joiner {
            return Err(Error::Control);
        }
        let pending = self
            .pending_offer
            .take()
            .ok_or(Error::Rtc(RtcError::ChangesOutOfOrder))?;
        self.mutate(move |rtc| Ok(sdp::accept_answer(rtc, pending, answer)?))
    }

    pub(super) fn handle_datagram(
        &mut self,
        now: Instant,
        source: SocketAddr,
        destination: SocketAddr,
        contents: &[u8],
    ) -> Result<(), Error> {
        let receive = Receive::new(Protocol::Udp, source, destination, contents)
            .map_err(|error| Error::Rtc(error.into()))?;
        self.now = self.now.max(now);
        let now = self.now;
        let close_notify = contents.starts_with(&[21, 0xfe, 0xfd]);
        let result = self.rtc.handle_input(Input::Receive(now, receive));
        self.receiving_close_notify = close_notify && result.is_ok();
        let drained = self.drain_from(Some(source));
        self.receiving_close_notify = false;
        match result {
            Ok(()) => drained,
            Err(error) => {
                drained?;
                Err(Error::Rtc(error))
            }
        }
    }

    pub(super) fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        let now = self.now;
        if self.next_playout.is_some_and(|due| due <= now) {
            self.next_playout = Some(now + PLAYOUT_INTERVAL);
            self.fill_playout()?;
            if self.next_timeout > now {
                return Ok(());
            }
        }
        self.mutate(move |rtc| Ok(rtc.handle_input(Input::Timeout(now))?))
    }

    fn fill_playout(&mut self) -> Result<(), Error> {
        let ahead = Some(Direction::Ahead);
        for _ in 0..self.inbound.output().missing_frames() {
            match self.jitter.step(self.now, self.inbound.output()) {
                Step::Wait => break,
                Step::Play(packet) => {
                    self.inbound.play(&packet, ahead).map_err(Error::Audio)?;
                }
                Step::Shorten(first, second, excess) => {
                    let removed = self
                        .inbound
                        .play_shortened([&first, &second], excess as usize, ahead)
                        .map_err(Error::Audio)?;
                    self.jitter.shortened(self.now, removed as u64);
                }
                Step::Conceal => {
                    self.concealed += 1;
                    self.inbound.conceal(ahead).map_err(Error::Audio)?;
                }
                Step::FadeOut => {
                    self.concealed += 1;
                    self.inbound.fade_out(ahead).map_err(Error::Audio)?;
                }
                Step::Silence => self.inbound.silence(ahead),
            }
        }
        Ok(())
    }

    /// Frames invented since last asked because a packet was missing or late.
    pub(super) fn take_concealed(&mut self) -> u64 {
        mem::take(&mut self.concealed)
    }

    pub(super) fn playout_delay(&self) -> Duration {
        self.jitter.backlog(self.inbound.output())
    }

    pub(super) fn advance_now(&mut self, now: Instant) {
        self.now = self.now.max(now);
    }

    #[cfg(test)]
    pub(super) fn invalidate_audio_sender(&mut self) {
        self.audio_mid = None;
    }

    pub(super) fn push_samples(&mut self, samples: &[f32]) -> Result<(), Error> {
        if self.sends_audio() {
            self.outbound.push(samples);
            self.write_available_packets()?;
        }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> Result<(), Error> {
        if self.sends_audio() {
            self.outbound.finish();
            self.write_available_packets()?;
        }
        Ok(())
    }

    fn sends_audio(&self) -> bool {
        self.ready && !self.local_muted && !self.interrupted
    }

    // Audio stops while nothing is confirmed, because 32,768 lost packets would make str0m
    // mistake later ones for old ones.
    fn observe_round_trips(&mut self, observed: Option<RoundTrips>) {
        let confirmed = match (self.round_trips, observed) {
            (Some(previous), Some(current)) => {
                previous.path == current.path && current.count > previous.count
            }
            _ => false,
        };
        self.round_trips = observed.or(self.round_trips);
        if confirmed {
            self.last_round_trip = self.now;
            if mem::take(&mut self.interrupted) {
                self.events.push(EngineEvent::Resumed);
            }
        } else if self.ready
            && !self.interrupted
            && self.now.duration_since(self.last_round_trip) >= INTERRUPTED_AFTER
        {
            self.interrupted = true;
            self.outbound.reset_for_mute();
            self.events.push(EngineEvent::Interrupted);
        }
    }

    pub(super) fn set_muted(&mut self, muted: bool) -> Result<(), Error> {
        self.local_muted = muted;
        if muted {
            self.outbound.reset_for_mute();
        }
        let Some(channel_id) = self.control_channel else {
            return Ok(());
        };
        let bytes = control::encode(Message::MuteState { muted }).map_err(|_| Error::Control)?;
        self.write_control(channel_id, &bytes)
    }

    pub(super) fn close(&mut self) -> Result<(), Error> {
        self.closing = true;
        if let Some(channel_id) = self.control_channel {
            self.mutate(|rtc| {
                rtc.direct_api().close_data_channel(channel_id);
                Ok(())
            })?;
        }
        self.mutate(|rtc| Ok(rtc.close()?))
    }

    pub(super) fn next_timeout(&self) -> Option<Instant> {
        if self.held {
            return None;
        }
        Some(
            self.next_playout
                .map_or(self.next_timeout, |playout| playout.min(self.next_timeout)),
        )
    }

    pub(super) fn take_transmits(&mut self) -> Vec<Transmit> {
        mem::take(&mut self.transmits)
    }

    pub(super) fn take_events(&mut self) -> Vec<EngineEvent> {
        mem::take(&mut self.events)
    }

    fn write_available_packets(&mut self) -> Result<(), Error> {
        while let Some(packet) = self.outbound.next_packet() {
            self.write_packet(&packet)?;
        }
        Ok(())
    }

    fn write_packet(&mut self, packet: &[u8]) -> Result<(), Error> {
        let mid = self.audio_mid.ok_or(Error::Rtc(RtcError::NoSenderSource))?;
        let now = self.now;
        let media_time = MediaTime::new(self.next_media_time, Frequency::FORTY_EIGHT_KHZ);
        self.mutate(|rtc| {
            Ok(rtc.writer(mid).ok_or(RtcError::NoSenderSource)?.write(
                opus_pt(),
                now,
                media_time,
                packet.to_vec(),
            )?)
        })?;
        self.next_media_time += FRAME_SAMPLES;
        Ok(())
    }

    fn write_control(&mut self, channel_id: ChannelId, bytes: &[u8]) -> Result<(), Error> {
        self.mutate(|rtc| {
            let mut channel = rtc.channel(channel_id).ok_or(Error::Control)?;
            if channel.write(true, bytes)? {
                Ok(())
            } else {
                Err(Error::Control)
            }
        })
    }

    fn mutate<T>(
        &mut self,
        mutation: impl FnOnce(&mut Rtc) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let result = mutation(&mut self.rtc);
        let drained = self.drain();
        match result {
            Ok(value) => drained.map(|()| value),
            Err(error) => {
                drained?;
                Err(error)
            }
        }
    }

    fn drain(&mut self) -> Result<(), Error> {
        self.drain_from(None)
    }

    fn drain_from(&mut self, receive_source: Option<SocketAddr>) -> Result<(), Error> {
        if self.held {
            return Ok(());
        }
        let mut queued = VecDeque::new();
        loop {
            self.poll_to_timeout(&mut queued)?;
            let mut rtc_mutation = None;
            while let Some(event) = queued.pop_front() {
                match self.apply_event_from(event, receive_source)? {
                    EventEffect::None => {}
                    EventEffect::RtcMutation(result) => {
                        rtc_mutation = Some(result);
                        break;
                    }
                }
            }
            let Some(result) = rtc_mutation else {
                return Ok(());
            };
            let drained = self.poll_to_timeout(&mut queued);
            match result {
                Ok(()) => drained?,
                Err(error) => {
                    drained?;
                    return Err(error);
                }
            }
        }
    }

    fn poll_to_timeout(&mut self, queued: &mut VecDeque<Event>) -> Result<(), Error> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(timeout) => {
                    self.next_timeout = timeout;
                    return Ok(());
                }
                Output::Transmit(transmit) => self.transmits.push(transmit),
                Output::Event(event) => queued.push_back(event),
            }
        }
    }

    #[cfg(test)]
    fn apply_event(&mut self, event: Event) -> Result<EventEffect, Error> {
        self.apply_event_from(event, None)
    }

    fn apply_event_from(
        &mut self,
        event: Event,
        receive_source: Option<SocketAddr>,
    ) -> Result<EventEffect, Error> {
        match event {
            Event::Connected => {
                if self.rtc.direct_api().dtls_protocol_version() != Some(ProtocolVersion::DTLS1_2) {
                    return Err(Error::Control);
                }
                self.transport_connected = true;
                self.events.push(EngineEvent::DtlsConnected {
                    dtls_version: NegotiatedDtlsVersion::Dtls12,
                });
                self.maybe_ready();
                Ok(EventEffect::None)
            }
            Event::ChannelOpen(channel_id, label) => self.open_control(channel_id, label),
            Event::ChannelData(data) => {
                self.read_control_from(data, receive_source)?;
                Ok(EventEffect::None)
            }
            Event::ChannelClose(_) if self.closing => Ok(EventEffect::None),
            Event::ChannelClose(_) => Err(Error::Control),
            Event::IceConnectionStateChange(state) => {
                self.events.push(EngineEvent::IceState(ice_state(state)));
                if state == IceConnectionState::Disconnected
                    && !self.closing
                    && !self.receiving_close_notify
                {
                    Err(Error::Control)
                } else {
                    Ok(EventEffect::None)
                }
            }
            Event::PeerStats(stats) => {
                self.observe_round_trips(stats.selected_candidate_pair.map(|pair| RoundTrips {
                    path: (pair.local.addr, pair.remote.addr),
                    count: pair.responses_received,
                }));
                Ok(EventEffect::None)
            }
            Event::MediaData(data)
                if self.ready && Some(data.mid) == self.audio_mid && data.pt == opus_pt() =>
            {
                self.receive_media(data.time, **data.seq_range.end(), data.data);
                Ok(EventEffect::None)
            }
            Event::Closed if self.closing || self.receiving_close_notify => {
                self.closed = true;
                self.events.push(EngineEvent::Closed);
                Ok(EventEffect::None)
            }
            Event::Closed => Err(Error::Control),
            _ => Ok(EventEffect::None),
        }
    }

    fn receive_media(&mut self, time: MediaTime, sequence: u64, data: Arc<[u8]>) {
        self.jitter
            .insert(self.now, sequence, data.clone(), self.inbound.output());
        self.next_playout.get_or_insert(self.now);
        self.events.push(EngineEvent::Media { time, data });
    }

    fn open_control(&mut self, channel_id: ChannelId, label: String) -> Result<EventEffect, Error> {
        if self.control_channel.is_some()
            || self.role == Role::Joiner && self.offered_control_channel != Some(channel_id)
        {
            return Err(Error::Control);
        }
        let expected = sdp::control_channel_config();
        let bytes = control::encode(Message::InitialState {
            seat: self.role.local_seat(),
            muted: self.local_muted,
        })
        .map_err(|_| Error::Control)?;
        let mut channel = self.rtc.channel(channel_id).ok_or(Error::Control)?;
        if label != expected.label || channel.config() != Some(&expected) {
            return Err(Error::Control);
        }
        let written = channel.write(true, &bytes).map_err(Error::Rtc);
        let result = match written {
            Ok(true) => {
                self.control_channel = Some(channel_id);
                self.local_initial_written = true;
                self.maybe_ready();
                Ok(())
            }
            Ok(false) => Err(Error::Control),
            Err(error) => Err(error),
        };
        Ok(EventEffect::RtcMutation(result))
    }

    #[cfg(test)]
    fn read_control(&mut self, data: ChannelData) -> Result<(), Error> {
        self.read_control_from(data, None)
    }

    fn read_control_from(
        &mut self,
        data: ChannelData,
        receive_source: Option<SocketAddr>,
    ) -> Result<(), Error> {
        if self.control_channel != Some(data.id) || !data.binary {
            return Err(Error::Control);
        }
        match control::decode(&data.data).map_err(|_| Error::Control)? {
            Message::InitialState { seat, muted }
                if !self.ready
                    && !self.peer_initial_received
                    && seat == self.role.expected_peer_seat() =>
            {
                let peer_address = receive_source.ok_or(Error::Control)?;
                self.peer_initial_received = true;
                self.authenticated_peer_address = Some(peer_address);
                self.peer_muted = muted;
                self.maybe_ready();
                Ok(())
            }
            Message::MuteState { muted } if self.ready => {
                if muted != self.peer_muted {
                    self.peer_muted = muted;
                    self.events.push(EngineEvent::PeerMuted(muted));
                }
                Ok(())
            }
            _ => Err(Error::Control),
        }
    }

    fn maybe_ready(&mut self) {
        if !self.ready
            && self.transport_connected
            && self.rtc.is_connected()
            && self.control_channel.is_some()
            && self.local_initial_written
            && self.peer_initial_received
            && let Some(peer_address) = self.authenticated_peer_address
        {
            self.ready = true;
            self.last_round_trip = self.now;
            self.events.push(EngineEvent::SecureReady {
                local_seat: self.role.local_seat(),
                peer_seat: self.role.expected_peer_seat(),
                peer_muted: self.peer_muted,
                peer_address,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::atomic::AtomicU64;

    use ringbuf::HeapCons;
    use ringbuf::traits::{Consumer, Observer, Split};

    use crate::audio::brir::Brirs;
    use crate::audio::codec::{CodecError, Decoder};
    use crate::audio::convolve::Convolver;
    use crate::audio::playback::{LiveCore, crossfade_frames, live_core};
    use crate::net::direct::capability::Capability;
    use crate::net::direct::peer_media::{MAX_HOSTS, PeerMedia};
    use crate::net::direct::reply::{self, Reply};
    use crate::net::peer_audio::{InboundInput, InboundRenderer, OutboundSender};
    use crate::tuning::{CONVOLVE_PARTITION_LEN, DRY_LANE_SCALE, PLAYOUT_RING_MS, samples_at_rate};
    use std::net::SocketAddrV4;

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
        left_playout: HeapCons<[f32; 5]>,
        right_playout: HeapCons<[f32; 5]>,
    }

    impl Pair {
        fn negotiating() -> Result<Self, Error> {
            Self::negotiating_with_mutes(false, false)
        }

        fn negotiating_with_mutes(left_muted: bool, right_muted: bool) -> Result<Self, Error> {
            let now = Instant::now();
            let left_address = "127.0.0.1:41000".parse().unwrap();
            let right_address = "127.0.0.1:41001".parse().unwrap();
            let (mut left, left_playout) = test_engine(now, Role::Joiner)?;
            let (mut right, right_playout) = test_engine(now, Role::Minter)?;
            left.set_muted(left_muted)?;
            right.set_muted(right_muted)?;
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
                left_playout,
                right_playout,
            })
        }

        fn dtls_connected() -> Result<Self, Error> {
            let mut pair = Self::negotiating()?;
            pair.pump_until(|pair| pair.both_dtls_connected())?;
            Ok(pair)
        }

        fn ready() -> Result<Self, Error> {
            let mut pair = Self::negotiating()?;
            pair.pump_until(|pair| pair.both_ready())?;
            Ok(pair)
        }

        fn ready_with_mutes(left_muted: bool, right_muted: bool) -> Result<Self, Error> {
            let mut pair = Self::negotiating_with_mutes(left_muted, right_muted)?;
            pair.pump_until(|pair| pair.both_ready())?;
            Ok(pair)
        }

        fn awaiting_joiner_initial() -> Result<Self, Error> {
            let mut pair = Self::negotiating()?;
            pair.pump_until(|pair| {
                pair.left.control_channel.is_some() && pair.right.control_channel.is_some()
            })?;
            assert!(!ready(&pair.right_events));
            pair.discard_pending_output();
            Ok(pair)
        }

        fn both_dtls_connected(&self) -> bool {
            dtls_connected(&self.left_events) && dtls_connected(&self.right_events)
        }

        fn both_ready(&self) -> bool {
            ready(&self.left_events) && ready(&self.right_events)
        }

        fn pump_until(&mut self, done: impl Fn(&Self) -> bool) -> Result<(), Error> {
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

        fn play_right_for(&mut self, duration: Duration) {
            self.now += duration;
            self.right.handle_timeout(self.now).unwrap();
        }

        fn pump_until_error(&mut self) -> Error {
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

        fn step(&mut self) -> Result<(), Error> {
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

            let deadline = self
                .left
                .next_timeout()
                .unwrap()
                .min(self.right.next_timeout().unwrap());
            self.now = deadline.max(self.now + Duration::from_millis(1));
            if self.left.next_timeout().unwrap() <= self.now {
                self.left.handle_timeout(self.now)?;
            }
            if self.right.next_timeout().unwrap() <= self.now {
                self.right.handle_timeout(self.now)?;
            }
            self.harvest_events();
            Ok(())
        }

        fn deliver(&mut self, from: Side, transmit: Transmit) -> Result<(), Error> {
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

    fn test_engine(now: Instant, role: Role) -> Result<(Engine, HeapCons<[f32; 5]>), Error> {
        let LiveCore { reset, .. } = live_core(48_000, 1, 1, 1, 1);
        let (playout, consumer) = ringbuf::HeapRb::<[f32; 5]>::new(1 << 16).split();
        let inbound = InboundInput {
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout,
            reset,
            overflows: Arc::new(AtomicU64::new(0)),
        };
        Ok((
            Engine::new(
                now,
                role,
                EngineOptions::default(),
                48_000,
                InboundRenderer::new(inbound),
            )?,
            consumer,
        ))
    }

    fn take_rtp(pair: &mut Pair) -> Transmit {
        for _ in 0..100 {
            let mut rtp = pair
                .left
                .take_transmits()
                .into_iter()
                .filter(|transmit| {
                    transmit.contents.len() >= 12
                        && transmit.contents[0] >> 6 == 2
                        && transmit.contents[1] & 0x7f == 111
                })
                .collect::<Vec<_>>();
            if rtp.len() == 1 {
                return rtp.pop().unwrap();
            }
            assert!(
                rtp.is_empty(),
                "one encoded frame produces at most one RTP datagram"
            );
            let deadline = pair.left.next_timeout().unwrap();
            pair.now = deadline.max(pair.now + Duration::from_millis(1));
            pair.left.handle_timeout(pair.now).unwrap();
        }
        panic!("RTP datagram was not produced")
    }

    fn drain_playout(playout: &mut HeapCons<[f32; 5]>) -> Vec<[f32; 5]> {
        std::iter::from_fn(|| playout.try_pop()).collect()
    }

    fn ahead_oracle(packets: &[Arc<[u8]>]) -> Vec<[f32; 5]> {
        let packets: Vec<_> = packets.iter().cloned().map(Some).collect();
        ahead_oracle_with_losses(&packets)
    }

    fn ahead_oracle_with_losses(packets: &[Option<Arc<[u8]>>]) -> Vec<[f32; 5]> {
        let mut decoder = Decoder::new().unwrap();
        let brirs = Brirs::prepare(48_000).unwrap();
        let mut centre = Convolver::new(brirs.centre().ir());
        let mut ahead = Convolver::new(brirs.seat_for(Direction::Ahead).ir());
        let mut accumulated = Vec::new();
        let mut output = Vec::new();
        let fade_frames = crossfade_frames(48_000);
        let mut fade_position = 0;

        for packet in packets {
            accumulated.extend_from_slice(match packet {
                Some(packet) => decoder.decode(packet).unwrap(),
                None => decoder.conceal().unwrap(),
            });
            let block_len = accumulated.len() / CONVOLVE_PARTITION_LEN * CONVOLVE_PARTITION_LEN;
            if block_len == 0 {
                continue;
            }
            let emitted = &accumulated[..block_len];
            let mut centre_l = vec![0.0; block_len];
            let mut centre_r = vec![0.0; block_len];
            centre.process(emitted, &mut centre_l, &mut centre_r);
            let mut ahead_l = vec![0.0; block_len];
            let mut ahead_r = vec![0.0; block_len];
            ahead.process(emitted, &mut ahead_l, &mut ahead_r);
            for index in 0..block_len {
                let dry = emitted[index] * DRY_LANE_SCALE;
                let weight = (fade_position + 1).min(fade_frames) as f32 / fade_frames as f32;
                output.push([
                    dry,
                    centre_l[index],
                    centre_r[index],
                    dry * (1.0 - weight) + ahead_l[index] * weight,
                    dry * (1.0 - weight) + ahead_r[index] * weight,
                ]);
                fade_position += 1;
            }
            accumulated.drain(..block_len);
        }
        output
    }

    fn rejected_control(bytes: &[u8], binary: bool) {
        let mut pair = Pair::awaiting_joiner_initial().unwrap();
        let error = pair
            .right
            .read_control(ChannelData {
                id: pair.right.control_channel.unwrap(),
                binary,
                data: bytes.to_vec(),
            })
            .unwrap_err();
        assert!(matches!(error, Error::Control));
        assert!(!ready(&pair.right_events));
    }

    fn dtls_connected(events: &[EngineEvent]) -> bool {
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::DtlsConnected { .. }))
    }

    fn ready(events: &[EngineEvent]) -> bool {
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::SecureReady { .. }))
    }

    fn pcm_frame(frame_index: usize) -> Vec<f32> {
        (0..480)
            .map(|sample| {
                let index = frame_index * 480 + sample;
                let time = index as f32 / SAMPLE_RATE;
                0.2 * (TAU * 220.0 * time).sin() + 0.1 * (TAU * 880.0 * time).sin()
            })
            .collect()
    }

    fn outbound_packet(frame: &[f32]) -> Vec<u8> {
        let mut sender = OutboundSender::new(48_000);
        sender.push(frame);
        sender.next_packet().unwrap()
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

    fn peer_mutes(events: &[EngineEvent]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::PeerMuted(muted) => Some(*muted),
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
    fn dtls_connection_alone_is_not_secure_readiness() {
        let mut pair = Pair::dtls_connected().unwrap();

        assert!(!ready(&pair.left_events));
        assert!(!ready(&pair.right_events));
        pair.pump_until(|pair| pair.both_ready()).unwrap();
        assert!(pair.left_events.contains(&EngineEvent::SecureReady {
            local_seat: 1,
            peer_seat: 0,
            peer_muted: false,
            peer_address: pair.right_address,
        }));
        assert!(pair.right_events.contains(&EngineEvent::SecureReady {
            local_seat: 0,
            peer_seat: 1,
            peer_muted: false,
            peer_address: pair.left_address,
        }));
        assert!(matches!(pair.left.create_offer(), Err(Error::Control)));
        assert_eq!(
            pair.left
                .rtc
                .channel(pair.left.control_channel.unwrap())
                .unwrap()
                .config(),
            Some(&sdp::control_channel_config())
        );
        assert_eq!(
            pair.right
                .rtc
                .channel(pair.right.control_channel.unwrap())
                .unwrap()
                .config(),
            Some(&sdp::control_channel_config())
        );
    }

    #[test]
    fn initial_mute_state_is_part_of_secure_readiness() {
        let pair = Pair::ready_with_mutes(true, false).unwrap();

        assert!(pair.left_events.contains(&EngineEvent::SecureReady {
            local_seat: 1,
            peer_seat: 0,
            peer_muted: false,
            peer_address: pair.right_address,
        }));
        assert!(pair.right_events.contains(&EngineEvent::SecureReady {
            local_seat: 0,
            peer_seat: 1,
            peer_muted: true,
            peer_address: pair.left_address,
        }));
    }

    #[test]
    fn mute_updates_are_ordered_bidirectional_and_idempotent() {
        let mut pair = Pair::ready_with_mutes(true, false).unwrap();
        pair.discard_pending_output();
        pair.left_events.clear();
        pair.right_events.clear();

        pair.left.set_muted(false).unwrap();
        pair.left.set_muted(true).unwrap();
        pair.left.set_muted(true).unwrap();
        pair.right.set_muted(true).unwrap();
        pair.right.set_muted(false).unwrap();
        pair.right.set_muted(false).unwrap();
        pair.pump_until(|pair| {
            peer_mutes(&pair.left_events).len() == 2 && peer_mutes(&pair.right_events).len() == 2
        })
        .unwrap();

        assert_eq!(peer_mutes(&pair.left_events), [true, false]);
        assert_eq!(peer_mutes(&pair.right_events), [false, true]);
    }

    #[test]
    fn mute_change_after_channel_open_is_not_lost_before_local_readiness() {
        let mut pair = Pair::awaiting_joiner_initial().unwrap();
        assert!(!pair.right.ready);

        pair.right.set_muted(true).unwrap();
        pair.pump_until(|pair| pair.both_ready() && peer_mutes(&pair.left_events) == [true])
            .unwrap();

        assert!(pair.right.ready);
        assert!(pair.left.peer_muted);
    }

    #[test]
    fn wrong_malformed_oversized_and_text_control_messages_fail_before_readiness() {
        let wrong_seat = control::encode(Message::InitialState {
            seat: 0,
            muted: false,
        })
        .unwrap();
        rejected_control(&wrong_seat, true);
        rejected_control(b"RSC1 malformed", true);
        rejected_control(&[0; 65], true);
        let initial = control::encode(Message::InitialState {
            seat: 1,
            muted: false,
        })
        .unwrap();
        rejected_control(&initial, false);
    }

    #[test]
    fn an_unexpected_channel_fails_before_readiness() {
        let mut pair = Pair::negotiating().unwrap();
        pair.left
            .mutate(|rtc| {
                rtc.direct_api()
                    .create_data_channel(str0m::channel::ChannelConfig {
                        label: "unexpected".to_owned(),
                        ..Default::default()
                    });
                Ok(())
            })
            .unwrap();

        let error = pair.pump_until_error();
        assert!(matches!(error, Error::Control));
        assert!(!ready(&pair.left_events));
        assert!(!ready(&pair.right_events));
    }

    #[test]
    fn two_engines_complete_sdp_ice_and_negotiated_dtls_12() {
        let pair = Pair::dtls_connected().unwrap();

        for events in [&pair.left_events, &pair.right_events] {
            assert!(events.iter().any(|event| matches!(
                event,
                EngineEvent::DtlsConnected {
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
    fn media_is_dropped_before_readiness_and_not_queued() {
        let dropped = pcm_frame(0);
        let mut pair = Pair::awaiting_joiner_initial().unwrap();
        assert!(pair.left.ready);
        assert!(!pair.right.ready);

        pair.right.push_samples(&dropped).unwrap();
        assert!(pair.right.take_transmits().is_empty());
        assert_eq!(pair.right.next_media_time, 0);

        pair.left.push_samples(&dropped).unwrap();
        let mut media_transmits = Vec::new();
        for _ in 0..100 {
            media_transmits.extend(
                pair.left
                    .take_transmits()
                    .into_iter()
                    .filter(|transmit| transmit.contents[0] >> 6 == 2),
            );
            if !media_transmits.is_empty() {
                break;
            }
            let deadline = pair.left.next_timeout().unwrap();
            pair.now = deadline.max(pair.now + Duration::from_millis(1));
            pair.left.handle_timeout(pair.now).unwrap();
        }
        assert!(!media_transmits.is_empty());
        for transmit in media_transmits {
            pair.deliver(Side::Left, transmit).unwrap();
        }
        pair.harvest_events();
        assert!(media(&pair.right_events).is_empty());

        let mut ready_pair = Pair::ready().unwrap();
        ready_pair.discard_pending_output();
        let sent = pcm_frame(1);
        let expected = outbound_packet(&sent);
        ready_pair.left.push_samples(&sent).unwrap();
        ready_pair
            .pump_until(|pair| !media(&pair.right_events).is_empty())
            .unwrap();
        assert_eq!(&*media(&ready_pair.right_events)[0].1, expected.as_slice());
    }

    #[test]
    fn finish_sends_one_zero_padded_pcm_tail() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();
        let frame = pcm_frame(0);
        let tail = &frame[..137];
        let mut sender = OutboundSender::new(48_000);
        sender.push(tail);
        sender.finish();
        let expected = sender.next_packet().unwrap();

        pair.left.push_samples(tail).unwrap();
        assert_eq!(pair.left.next_media_time, 0);
        pair.left.finish().unwrap();
        assert_eq!(pair.left.next_media_time, 480);
        pair.pump_until(|pair| !media(&pair.right_events).is_empty())
            .unwrap();

        assert_eq!(&*media(&pair.right_events)[0].1, expected.as_slice());
    }

    #[test]
    fn muting_drops_pending_pcm_before_unmute() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();
        let stale = pcm_frame(0);
        let muted = pcm_frame(1);
        let fresh = pcm_frame(2);
        let expected = outbound_packet(&fresh);

        pair.left.push_samples(&stale[..137]).unwrap();
        pair.left.set_muted(true).unwrap();
        pair.left.push_samples(&muted).unwrap();
        pair.left.set_muted(false).unwrap();
        pair.left.push_samples(&fresh).unwrap();
        pair.pump_until(|pair| !media(&pair.right_events).is_empty())
            .unwrap();

        let received = media(&pair.right_events);
        assert_eq!(received.len(), 1);
        assert_eq!(&*received[0].1, expected.as_slice());
    }

    #[test]
    fn shared_pcm_sender_crosses_srtp_byte_identically() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();
        let frame = pcm_frame(0);
        let expected = outbound_packet(&frame);

        pair.left.push_samples(&frame).unwrap();

        assert_eq!(pair.left.next_media_time, 480);
        pair.pump_until(|pair| !media(&pair.right_events).is_empty())
            .unwrap();
        assert_eq!(&*media(&pair.right_events)[0].1, expected.as_slice());
        assert!(!pair.wire.is_empty());
        assert!(pair.wire.iter().all(|datagram| {
            !datagram
                .contents
                .windows(expected.len())
                .any(|window| window == expected)
        }));
    }

    #[test]
    fn consecutive_frames_advance_media_time_by_480_on_the_48_khz_clock() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();

        for frame_index in 0..2 {
            pair.left.push_samples(&pcm_frame(frame_index)).unwrap();
            pair.pump_until(|pair| media(&pair.right_events).len() == frame_index + 1)
                .unwrap();
        }

        let received = media(&pair.right_events);
        assert_eq!(received[0].0.denom(), 48_000);
        assert_eq!(received[1].0.denom(), 48_000);
        assert_eq!(received[1].0.numer() - received[0].0.numer(), 480);
    }

    #[test]
    fn encrypted_media_uses_fixed_ahead_spatial_rendering() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();
        pair.left_events.clear();
        pair.right_events.clear();
        pair.left.push_samples(&pcm_frame(0)).unwrap();
        let datagram = take_rtp(&mut pair);
        pair.deliver(Side::Left, datagram).unwrap();
        pair.harvest_events();
        pair.play_right_for(Duration::from_millis(20));

        let received = media(&pair.right_events);
        assert_eq!(received.len(), 1);
        let expected = ahead_oracle(&[received[0].1.clone()]);
        let played = drain_playout(&mut pair.right_playout);
        assert_eq!(played[..expected.len()], expected);
    }

    #[test]
    fn swapped_packets_play_in_order_and_a_lost_one_is_concealed_in_its_place() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();
        pair.left_events.clear();
        pair.right_events.clear();
        let mut datagrams = Vec::new();
        for frame in 0..5 {
            pair.left.push_samples(&pcm_frame(frame)).unwrap();
            datagrams.push(Some(take_rtp(&mut pair)));
        }

        for index in [0, 2, 1, 4] {
            let datagram = datagrams[index].take().unwrap();
            pair.deliver(Side::Left, datagram).unwrap();
        }
        pair.harvest_events();
        let mut played = Vec::new();
        for _ in 0..8 {
            pair.play_right_for(Duration::from_millis(5));
            played.extend(drain_playout(&mut pair.right_playout));
        }

        let packets: Vec<_> = media(&pair.right_events)
            .into_iter()
            .map(|(_, packet)| Some(packet))
            .collect();
        let [zero, two, one, four] = packets.try_into().unwrap();
        let expected = ahead_oracle_with_losses(&[zero, one, two, None, four]);
        assert_eq!(played[..expected.len()], expected);
    }

    #[test]
    fn a_late_packet_after_a_mute_does_not_silence_the_call() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();
        let send = |pair: &mut Pair, frame| {
            pair.left.push_samples(&pcm_frame(frame)).unwrap();
            take_rtp(pair)
        };
        let first = send(&mut pair, 0);
        let late = send(&mut pair, 1);
        let third = send(&mut pair, 2);
        for datagram in [first, third] {
            pair.deliver(Side::Left, datagram).unwrap();
        }
        for _ in 0..500 {
            pair.play_right_for(Duration::from_millis(5));
            drain_playout(&mut pair.right_playout);
        }

        pair.deliver(Side::Left, late).unwrap();
        pair.play_right_for(Duration::from_millis(40));
        drain_playout(&mut pair.right_playout);
        pair.right.take_concealed();
        for frame in 3..20 {
            let datagram = send(&mut pair, frame);
            pair.deliver(Side::Left, datagram).unwrap();
        }
        let mut played = Vec::new();
        for _ in 0..4 {
            pair.play_right_for(Duration::from_millis(5));
            played.extend(drain_playout(&mut pair.right_playout));
        }

        assert!(played.iter().any(|quintet| quintet[0].abs() > 0.05));
        assert_eq!(
            pair.right.take_concealed(),
            0,
            "speech after the late packet was replaced"
        );
    }

    #[test]
    fn real_playback_never_runs_dry_whatever_the_device_takes_at_once() {
        for (rate, callback) in [
            (48_000, 512),
            (48_000, 1_024),
            (48_000, 2_048),
            (44_100, 1_024),
            (24_000, 1_024),
        ] {
            let start = Instant::now();
            let capacity = samples_at_rate(PLAYOUT_RING_MS, rate);
            let LiveCore {
                mut renderer,
                playout,
                reset,
                underruns,
                ..
            } = live_core(rate, 2, capacity, 1, 1);
            let inbound = InboundRenderer::new(InboundInput {
                output_rate: rate,
                brirs: Brirs::prepare(rate).unwrap(),
                playout,
                reset,
                overflows: Arc::new(AtomicU64::new(0)),
            });
            let options = EngineOptions::default();
            let mut engine = Engine::new(start, Role::Joiner, options, 48_000, inbound).unwrap();
            let mut sender = OutboundSender::new(48_000);
            let mut output = vec![0.0f32; callback * 2];
            let mut taken = 0;
            let mut quiet = 0;
            for ms in 0..3_000 {
                let now = start + Duration::from_millis(ms);
                let sequence = ms / 10;
                if ms % 10 == 0 {
                    sender.push(&pcm_frame(sequence as usize));
                    let packet = Arc::from(sender.next_packet().unwrap());
                    if sequence % 40 != 2 {
                        engine.advance_now(now);
                        let time = MediaTime::new(sequence * 480, Frequency::FORTY_EIGHT_KHZ);
                        engine.receive_media(time, sequence, packet);
                    }
                }
                if engine.next_playout.is_some_and(|due| due <= now) {
                    engine.now = now;
                    engine.fill_playout().unwrap();
                    engine.next_playout = Some(now + PLAYOUT_INTERVAL);
                }
                if ms * u64::from(rate) / 1_000 >= taken {
                    taken += callback as u64;
                    renderer.render(&mut output);
                    let silent = output.iter().all(|sample| sample.abs() < 0.001);
                    quiet += usize::from(ms > 500 && silent);
                }
            }

            assert_eq!(quiet, 0, "{callback} frames at {rate} Hz fell silent");
            let underruns = underruns.load(std::sync::atomic::Ordering::Relaxed);
            assert!(
                underruns <= 1,
                "{callback} frames at {rate} Hz ran dry {underruns} times"
            );
        }
    }

    #[test]
    fn failed_engine_construction_returns_the_renderer_for_a_fresh_attempt() {
        let now = Instant::now();
        let LiveCore { reset, .. } = live_core(48_000, 1, 1, 1, 1);
        let (playout, _consumer) = ringbuf::HeapRb::<[f32; 5]>::new(1 << 16).split();
        let inbound = InboundRenderer::new(InboundInput {
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout,
            reset,
            overflows: Arc::new(AtomicU64::new(0)),
        });

        let (construction_error, inbound) = match Engine::new_recoverable_with_initialise(
            now,
            Role::Minter,
            EngineOptions::default(),
            48_000,
            inbound,
            |_| Err(Error::Control),
        ) {
            Ok(_) => panic!("injected construction failure expected"),
            Err(failure) => failure,
        };

        assert!(matches!(construction_error, Error::Control));
        Engine::new(
            now,
            Role::Minter,
            EngineOptions::default(),
            48_000,
            *inbound,
        )
        .unwrap();
    }

    #[test]
    fn a_reused_renderer_resets_between_sequential_engine_attempts() {
        let now = Instant::now();
        let LiveCore {
            mut renderer,
            playout,
            reset,
            ..
        } = live_core(48_000, 2, 4096, 4096, 4096);
        let inbound = InboundRenderer::new(InboundInput {
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout,
            reset,
            overflows: Arc::new(AtomicU64::new(0)),
        });
        let mut first =
            Engine::new(now, Role::Joiner, EngineOptions::default(), 48_000, inbound).unwrap();
        let mut first_sender = OutboundSender::new(48_000);
        first_sender.push(&pcm_frame(0));
        first.receive_media(
            MediaTime::new(0, Frequency::FORTY_EIGHT_KHZ),
            0,
            Arc::from(first_sender.next_packet().unwrap()),
        );
        let started = now + Duration::from_millis(20);
        first.handle_timeout(started).unwrap();
        assert!(first.inbound.output().queued > 0);

        let inbound = first.into_inbound();
        let mut second =
            Engine::new(now, Role::Joiner, EngineOptions::default(), 48_000, inbound).unwrap();
        let mut discarded = [9.0f32; 2];
        renderer.render(&mut discarded);
        assert_eq!(discarded, [0.0; 2]);

        let mut second_sender = OutboundSender::new(48_000);
        let mut packets = Vec::new();
        for frame_index in 1..=4 {
            second_sender.push(&pcm_frame(frame_index));
            let packet: Arc<[u8]> = Arc::from(second_sender.next_packet().unwrap());
            second.receive_media(
                MediaTime::new(
                    (frame_index as u64 - 1) * FRAME_SAMPLES,
                    Frequency::FORTY_EIGHT_KHZ,
                ),
                frame_index as u64,
                packet.clone(),
            );
            packets.push(packet);
        }
        second.handle_timeout(started).unwrap();
        let expected = ahead_oracle(&packets)
            .into_iter()
            .flat_map(|quintet| [quintet[3], quintet[4]])
            .collect::<Vec<_>>();
        let mut output = vec![9.0; expected.len()];
        renderer.render(&mut output);
        assert_eq!(output, expected);
    }

    #[test]
    fn authenticated_malformed_opus_fails_with_an_audio_error() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();
        pair.left_events.clear();
        pair.right_events.clear();
        pair.left.write_packet(&[0b0000_0001, 0xff]).unwrap();

        let datagram = take_rtp(&mut pair);
        pair.deliver(Side::Left, datagram).unwrap();
        pair.now += Duration::from_millis(20);
        let error = pair.right.handle_timeout(pair.now).unwrap_err();

        assert!(matches!(error, Error::Audio(CodecError::InvalidPacket)));
        assert!(pair.right_playout.is_empty());
    }

    #[test]
    fn consistently_substituted_valid_fingerprint_fails_dtls() {
        let now = Instant::now();
        let left_address = "127.0.0.1:41000".parse().unwrap();
        let right_address = "127.0.0.1:41001".parse().unwrap();
        let (mut left, left_playout) = test_engine(now, Role::Joiner).unwrap();
        let (mut right, right_playout) = test_engine(now, Role::Minter).unwrap();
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
            left_playout,
            right_playout,
        };

        let error = pair.pump_until_error();
        assert!(error.to_string().contains("fingerprint"), "{error}");
        assert!(!dtls_connected(&pair.left_events));
        assert!(!dtls_connected(&pair.right_events));
    }

    #[test]
    fn a_fresh_attempt_has_no_discarded_channel_or_mute_state() {
        {
            let mut discarded = Pair::awaiting_joiner_initial().unwrap();
            let channel_id = discarded.right.control_channel.unwrap();
            let error = discarded
                .right
                .read_control(ChannelData {
                    id: channel_id,
                    binary: true,
                    data: b"malformed".to_vec(),
                })
                .unwrap_err();
            assert!(matches!(error, Error::Control));
        }

        let fresh = Pair::ready().unwrap();
        assert!(fresh.left.peer_initial_received);
        assert!(fresh.right.peer_initial_received);
        assert!(!fresh.left.peer_muted);
        assert!(!fresh.right.peer_muted);
        assert!(fresh.left_events.contains(&EngineEvent::SecureReady {
            local_seat: 1,
            peer_seat: 0,
            peer_muted: false,
            peer_address: fresh.right_address,
        }));
        assert!(fresh.right_events.contains(&EngineEvent::SecureReady {
            local_seat: 0,
            peer_seat: 1,
            peer_muted: false,
            peer_address: fresh.left_address,
        }));
        assert!(peer_mutes(&fresh.left_events).is_empty());
        assert!(peer_mutes(&fresh.right_events).is_empty());
    }

    #[test]
    fn unexpected_ice_disconnection_fails_before_and_after_readiness() {
        let mut negotiating = Pair::negotiating().unwrap();
        assert!(matches!(
            negotiating
                .left
                .apply_event(Event::IceConnectionStateChange(
                    str0m::IceConnectionState::Disconnected,
                )),
            Err(Error::Control)
        ));

        let mut ready = Pair::ready().unwrap();
        assert!(matches!(
            ready.right.apply_event(Event::IceConnectionStateChange(
                str0m::IceConnectionState::Disconnected,
            )),
            Err(Error::Control)
        ));
    }

    #[test]
    fn ice_disconnection_during_orderly_close_is_not_a_failure() {
        let mut pair = Pair::ready().unwrap();
        pair.left.close().unwrap();
        assert!(
            pair.left
                .apply_event(Event::IceConnectionStateChange(
                    str0m::IceConnectionState::Disconnected,
                ))
                .is_ok()
        );

        pair.right.receiving_close_notify = true;
        assert!(
            pair.right
                .apply_event(Event::IceConnectionStateChange(
                    str0m::IceConnectionState::Disconnected,
                ))
                .is_ok()
        );
    }

    #[test]
    fn closing_the_control_channel_fails_the_attempt() {
        let mut pair = Pair::awaiting_joiner_initial().unwrap();
        let channel_id = pair.left.control_channel.unwrap();
        let result = pair.left.mutate(|rtc| {
            rtc.direct_api().close_data_channel(channel_id);
            Ok(())
        });
        let error = match result {
            Ok(()) => pair.pump_until_error(),
            Err(error) => error,
        };

        assert!(matches!(error, Error::Control));
        assert!(!ready(&pair.right_events));
    }

    #[test]
    fn clean_close_drains_the_channel_and_dtls_close_notify() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();

        pair.left.close().unwrap();
        assert!(!pair.left.rtc.is_alive());
        let transmits = pair.left.take_transmits();
        assert!(transmits.iter().any(|transmit| {
            transmit.contents.len() >= 3
                && transmit.contents[0] == 21
                && transmit.contents[1..3] == [0xfe, 0xfd]
        }));
        assert!(matches!(
            pair.left.rtc.poll_output().unwrap(),
            Output::Timeout(_)
        ));
    }

    #[test]
    fn delivered_orderly_close_emits_closed() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();

        pair.left.close().unwrap();
        pair.pump_until(|pair| pair.right_events.contains(&EngineEvent::Closed))
            .unwrap();

        assert!(pair.right.closed);
    }

    #[test]
    fn closed_without_dtls_close_notify_fails_control() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();

        let error = match pair.right.apply_event(Event::Closed) {
            Ok(_) => panic!("association loss must fail"),
            Err(error) => error,
        };

        assert!(matches!(error, Error::Control));
        assert!(pair.right.take_events().is_empty());
    }

    #[test]
    fn forged_dtls_alert_cannot_emit_closed() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();

        pair.right
            .handle_datagram(
                pair.now,
                pair.left_address,
                pair.right_address,
                &[21, 0xfe, 0xfd, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0],
            )
            .unwrap();

        assert!(!pair.right.closed);
        assert!(pair.right.take_events().is_empty());
    }

    #[test]
    fn application_writes_use_an_advanced_monotonic_timestamp_without_firing_timeout() {
        let now = Instant::now();
        let advanced = now + Duration::from_secs(1);
        let (mut engine, _) = test_engine(now, Role::Joiner).unwrap();
        let deadline = engine.next_timeout();

        engine.advance_now(advanced);

        assert_eq!(engine.now, advanced);
        assert_eq!(engine.next_timeout(), deadline);
        assert!(engine.take_transmits().is_empty());
        assert!(engine.take_events().is_empty());
    }

    #[test]
    fn every_engine_mutation_is_drained_before_the_next_mutation() {
        let mut pair = Pair::ready().unwrap();
        pair.discard_pending_output();

        let left_timeout = pair.left.next_timeout().unwrap();
        pair.left.handle_timeout(left_timeout).unwrap();
        let right_timeout = pair.right.next_timeout().unwrap();
        pair.right.handle_timeout(right_timeout).unwrap();

        let frame = pcm_frame(0);
        pair.left.push_samples(&frame).unwrap();
        pair.left.push_samples(&frame).unwrap();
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

    struct Home {
        engine: Engine,
        playout: HeapCons<[f32; 5]>,
        host: SocketAddr,
        public: SocketAddr,
        allowed: Vec<(SocketAddr, Instant)>,
        events: Vec<EngineEvent>,
        last_arrival: Instant,
    }

    impl Home {
        fn interruptions(&self) -> usize {
            self.events
                .iter()
                .filter(|event| **event == EngineEvent::Interrupted)
                .count()
        }
    }

    struct WaitingJoiner {
        link: Capability,
        reply: Reply,
    }

    struct TwoHomes {
        joiner: Home,
        minter: Home,
        waiting: Option<WaitingJoiner>,
        now: Instant,
        guest_reaches_minter: bool,
        minter_reaches_guest: bool,
    }

    const FILTER_LIFETIME: Duration = Duration::from_secs(30);

    #[allow(clippy::too_many_arguments)]
    fn home(
        now: Instant,
        role: Role,
        identity: &Identity,
        credentials: IceCreds,
        host: &str,
        public: &str,
        spares: usize,
    ) -> Home {
        let LiveCore { reset, .. } = live_core(48_000, 1, 1, 1, 1);
        let (playout, consumer) = ringbuf::HeapRb::<[f32; 5]>::new(1 << 16).split();
        let inbound = InboundRenderer::new(InboundInput {
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout,
            reset,
            overflows: Arc::new(AtomicU64::new(0)),
        });
        let options = EngineOptions {
            identity: Some(identity.clone()),
            reply_credentials: Some(credentials),
        };
        let mut engine = Engine::new(now, role, options, 48_000, inbound).unwrap();
        let (host, public) = (host.parse().unwrap(), public.parse().unwrap());
        assert!(engine.add_local_candidate(host).unwrap());
        for spare in spare_hosts(host, spares) {
            assert!(engine.add_local_candidate(spare.into()).unwrap());
        }
        engine.add_public_candidate(public, host).unwrap();
        Home {
            engine,
            playout: consumer,
            host,
            public,
            allowed: Vec::new(),
            events: Vec::new(),
            last_arrival: now,
        }
    }

    // Fills the address limit, so the public route must survive ICE's pair limit.
    fn spare_hosts(host: SocketAddr, spares: usize) -> impl Iterator<Item = SocketAddrV4> {
        let SocketAddr::V4(host) = host else {
            panic!("IPv4 expected")
        };
        let [a, b, c, _] = host.ip().octets();
        (1..=spares as u8)
            .map(move |spare| SocketAddrV4::new([a, b, c, 100 + spare].into(), host.port()))
    }

    fn v4(address: &str) -> SocketAddrV4 {
        address.parse().unwrap()
    }

    impl TwoHomes {
        const JOINER: (&str, &str) = ("10.92.0.2:5000", "198.51.100.92:6000");
        const MINTER: (&str, &str) = ("10.91.0.2:5001", "198.51.100.91:6001");

        // Only the link and reply text cross between the two sides.
        fn paste_after(
            delay: Duration,
            spares: usize,
            tamper: impl FnOnce(PeerMedia, Role) -> PeerMedia,
        ) -> Self {
            let tamper = std::cell::RefCell::new(Some(tamper));
            let media = |role, identity: &Identity, (host, public)| {
                let hosts = std::iter::once(v4(host))
                    .chain(spare_hosts(v4(host).into(), spares))
                    .collect();
                let media =
                    PeerMedia::new(hosts, Some(v4(public)), identity.fingerprint()).unwrap();
                match role {
                    Role::Joiner => tamper.borrow_mut().take().unwrap()(media, role),
                    Role::Minter => media,
                }
            };
            let minter_identity = Identity::generate().unwrap();
            let link = Capability::mint(
                [v4("10.91.0.2:4000")],
                media(Role::Minter, &minter_identity, Self::MINTER),
            )
            .unwrap()
            .to_uri();

            let guest_link = Capability::parse(&link).unwrap();
            let joiner_identity = Identity::generate().unwrap();
            let nonce = Reply::fresh_nonce().unwrap();
            let joiner_credentials = reply::credentials(&guest_link, &nonce, Role::Joiner);
            let started = Instant::now();
            let mut joiner = home(
                started,
                Role::Joiner,
                &joiner_identity,
                joiner_credentials,
                Self::JOINER.0,
                Self::JOINER.1,
                spares,
            );
            let offer = joiner.engine.create_offer().unwrap();
            let reply = Reply::new(
                nonce,
                ValidatedOffer::parse(&offer).unwrap().mids().unwrap(),
                media(Role::Joiner, &joiner_identity, Self::JOINER),
            );
            let reply_text = reply.encode(&guest_link);

            let own_link = Capability::parse(&link).unwrap();
            let pasted = Reply::parse(&reply_text, &own_link).unwrap();
            let now = started + delay;
            let mut minter = home(
                now,
                Role::Minter,
                &minter_identity,
                pasted.credentials(&own_link, Role::Minter),
                Self::MINTER.0,
                Self::MINTER.1,
                spares,
            );
            let offer = sdp::rebuild_offer(
                pasted.media(),
                &pasted.credentials(&own_link, Role::Joiner),
                pasted.mids(),
            );
            minter
                .engine
                .accept_offer(ValidatedOffer::parse(&offer).expect("rebuilt offer validates"))
                .unwrap();
            joiner.engine.take_transmits();
            Self {
                joiner,
                minter,
                waiting: Some(WaitingJoiner {
                    link: guest_link,
                    reply,
                }),
                now,
                guest_reaches_minter: true,
                minter_reaches_guest: true,
            }
        }

        fn run(&mut self, duration: Duration) -> Result<(), Error> {
            let end = self.now + duration;
            let mut next_probe = self.now;
            while self.now < end {
                if self.waiting.is_some() && self.now >= next_probe && self.guest_reaches_minter {
                    let minter = self.minter.public;
                    self.joiner.allowed.push((minter, self.now));
                    next_probe = self.now + Duration::from_secs(5);
                }
                self.exchange()?;
                for home in [&mut self.joiner, &mut self.minter] {
                    if home
                        .engine
                        .next_timeout()
                        .is_some_and(|next| next <= self.now)
                    {
                        home.engine.handle_timeout(self.now)?;
                    }
                    home.events.extend(home.engine.take_events());
                }
                let next_timeout = [&self.joiner, &self.minter]
                    .iter()
                    .filter_map(|home| home.engine.next_timeout())
                    .chain(self.waiting.is_some().then_some(next_probe))
                    .min()
                    .unwrap_or(end);
                self.now = next_timeout.clamp(
                    self.now + Duration::from_millis(5),
                    end.max(self.now + Duration::from_millis(5)),
                );
            }
            Ok(())
        }

        fn exchange(&mut self) -> Result<(), Error> {
            for from_joiner in [true, false] {
                let delivered = if from_joiner {
                    self.guest_reaches_minter
                } else {
                    self.minter_reaches_guest
                };
                let (from, to) = if from_joiner {
                    (&mut self.joiner, &mut self.minter)
                } else {
                    (&mut self.minter, &mut self.joiner)
                };
                for transmit in from.engine.take_transmits() {
                    if transmit.source != from.host || transmit.destination != to.public {
                        continue;
                    }
                    from.allowed.push((to.public, self.now));
                    if !delivered {
                        continue;
                    }
                    let admitted = to.allowed.iter().any(|(remote, opened)| {
                        *remote == from.public && self.now - *opened < FILTER_LIFETIME
                    });
                    if !admitted {
                        continue;
                    }
                    to.last_arrival = self.now;
                    if let (false, Some(waiting)) = (from_joiner, &self.waiting) {
                        let WaitingJoiner { link, reply } = waiting;
                        let local = reply.credentials(link, Role::Joiner);
                        let remote = reply.credentials(link, Role::Minter);
                        if !reply::is_authenticated_contact(&transmit.contents, &local, &remote) {
                            continue;
                        }
                        let answer = sdp::rebuild_answer(link.media(), &remote, reply.mids());
                        let answer =
                            ValidatedAnswer::parse(&answer).expect("rebuilt answer validates");
                        to.engine.accept_first_contact(self.now, answer)?;
                        self.waiting = None;
                    }
                    to.engine.handle_datagram(
                        self.now,
                        from.public,
                        to.host,
                        &transmit.contents,
                    )?;
                }
            }
            Ok(())
        }

        fn set_connected(&mut self, guest_reaches_minter: bool, minter_reaches_guest: bool) {
            self.guest_reaches_minter = guest_reaches_minter;
            self.minter_reaches_guest = minter_reaches_guest;
        }

        fn both_ready(&self) -> bool {
            ready(&self.joiner.events) && ready(&self.minter.events)
        }

        fn assert_audio_and_control_both_ways(&mut self) {
            for home in [&mut self.joiner, &mut self.minter] {
                home.events.clear();
                drain_playout(&mut home.playout);
            }
            for frame in 0..20 {
                for home in [&mut self.joiner, &mut self.minter] {
                    home.engine.advance_now(self.now);
                    home.engine.push_samples(&pcm_frame(frame)).unwrap();
                }
                self.run(Duration::from_millis(10)).unwrap();
            }
            self.joiner.engine.set_muted(true).unwrap();
            self.minter.engine.set_muted(true).unwrap();
            self.run(Duration::from_secs(5)).unwrap();
            for home in [&mut self.joiner, &mut self.minter] {
                assert!(media(&home.events).len() >= 15, "audio did not flow");
                assert!(!home.playout.is_empty());
                assert_eq!(peer_mutes(&home.events), [true]);
            }
        }
    }

    #[test]
    fn a_link_and_reply_code_alone_connect_two_homes_after_a_slow_paste() {
        let mut homes =
            TwoHomes::paste_after(Duration::from_secs(9 * 60), MAX_HOSTS - 1, |media, _| media);

        homes.run(Duration::from_secs(5)).unwrap();

        assert!(homes.both_ready());
        homes.assert_audio_and_control_both_ways();
    }

    #[test]
    fn a_reply_code_call_resumes_after_a_minute_without_network() {
        let mut homes = TwoHomes::paste_after(Duration::ZERO, 0, |media, _| media);
        homes.run(Duration::from_secs(5)).unwrap();
        assert!(homes.both_ready());

        homes.set_connected(false, false);
        homes.run(Duration::from_secs(60)).unwrap();
        homes.set_connected(true, true);
        homes.run(Duration::from_secs(10)).unwrap();

        homes.assert_audio_and_control_both_ways();
    }

    #[test]
    fn a_substituted_reply_fingerprint_never_becomes_ready() {
        let mut homes = TwoHomes::paste_after(Duration::ZERO, 0, |media, _| {
            PeerMedia::new(media.hosts().to_vec(), media.public(), [0; 32]).unwrap()
        });

        assert!(homes.run(Duration::from_secs(10)).is_err());

        assert!(!ready(&homes.joiner.events) && !ready(&homes.minter.events));
        assert!(homes.joiner.playout.is_empty() && homes.minter.playout.is_empty());
    }

    impl TwoHomes {
        fn talk_for(&mut self, duration: Duration) -> Result<(), Error> {
            let end = self.now + duration;
            const FRAMES_PER_BURST: u32 = 50;
            let frame = pcm_frame(0);
            while self.now < end {
                for home in [&mut self.joiner, &mut self.minter] {
                    home.engine.advance_now(self.now);
                    for _ in 0..FRAMES_PER_BURST {
                        home.engine.push_samples(&frame)?;
                    }
                }
                self.run(Duration::from_millis(10) * FRAMES_PER_BURST)?;
            }
            Ok(())
        }
    }

    #[test]
    fn a_healthy_reply_code_call_outlasts_the_patience_window() {
        let mut homes = TwoHomes::paste_after(Duration::ZERO, 0, |media, _| media);
        homes.run(Duration::from_secs(5)).unwrap();
        homes.run(Duration::from_secs(15 * 60)).unwrap();
        for home in [&homes.joiner, &homes.minter] {
            assert_eq!(home.interruptions(), 0);
        }

        homes.assert_audio_and_control_both_ways();
    }

    #[test]
    fn audio_returns_after_eight_minutes_offline_while_both_keep_talking() {
        for (guest_reaches_minter, minter_reaches_guest) in
            [(false, false), (true, false), (false, true)]
        {
            let mut homes = TwoHomes::paste_after(Duration::ZERO, 0, |media, _| media);
            homes.run(Duration::from_secs(5)).unwrap();
            homes.talk_for(Duration::from_millis(500)).unwrap();

            homes.set_connected(guest_reaches_minter, minter_reaches_guest);
            homes.run(INTERRUPTED_AFTER * 2).unwrap();
            homes.talk_for(Duration::from_secs(8 * 60)).unwrap();
            for home in [&homes.joiner, &homes.minter] {
                assert_eq!(home.interruptions(), 1);
                assert!(!home.events.contains(&EngineEvent::Resumed));
            }
            for (home, reached) in [
                (&homes.minter, guest_reaches_minter),
                (&homes.joiner, minter_reaches_guest),
            ] {
                let still_arriving = homes.now - home.last_arrival < Duration::from_secs(15);
                assert_eq!(still_arriving, reached);
            }
            homes.set_connected(true, true);
            homes.run(Duration::from_secs(10)).unwrap();

            homes.assert_audio_and_control_both_ways();
        }
    }

    #[test]
    fn a_guest_who_never_returns_is_given_up_after_about_ten_minutes() {
        let mut homes = TwoHomes::paste_after(Duration::ZERO, 0, |media, _| media);
        homes.run(Duration::from_secs(5)).unwrap();
        homes.set_connected(false, false);
        let lost = homes.now;

        assert!(homes.run(Duration::from_secs(20 * 60)).is_err());

        let waited = homes.now - lost;
        assert!(
            (Duration::from_secs(9 * 60)..Duration::from_secs(12 * 60)).contains(&waited),
            "gave up after {waited:?}"
        );
    }

    #[test]
    fn only_growth_on_one_path_ends_an_interruption() {
        let mut homes = TwoHomes::paste_after(Duration::ZERO, 0, |media, _| media);
        homes.run(Duration::from_secs(5)).unwrap();
        let mut engine = homes.joiner.engine;
        let path = |port: u16| {
            let local = SocketAddr::from(([10, 0, 0, 1], port));
            (local, local)
        };
        let mut observe = |observed: Option<(u16, u64)>| {
            engine.observe_round_trips(observed.map(|(port, count)| RoundTrips {
                path: path(port),
                count,
            }));
            engine.now += Duration::from_secs(1);
            engine.interrupted
        };

        observe(Some((1, 40)));
        assert!(!observe(Some((1, 41))));
        for _ in 0..INTERRUPTED_AFTER.as_secs() {
            observe(None);
        }
        assert!(observe(None), "no selected path still counts as silence");
        assert!(observe(Some((1, 0))), "a reset is not a round trip");
        assert!(observe(Some((2, 90))), "nor is another path's old count");
        assert!(observe(Some((2, 90))));
        assert!(!observe(Some((2, 91))));
    }
}
