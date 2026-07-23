use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::audio::brir::Brirs;
use crate::audio::codec;
use crate::audio::convolve::Convolver;
use crate::audio::playback::{PlayoutProducer, ResetControl, crossfade_frames};
use crate::audio::resample::StreamResampler;
use crate::net::protocol::{Packet, decode, encode_audio, encode_ping};
use crate::net::session::{Connection, Session, Transition, Verdict};
use crate::seat::relative_azimuth;
use crate::tuning::{
    AUDIO_FRAME_MS, CONVOLVE_PARTITION_LEN, DRY_LANE_SCALE, MIN_RING_CAPACITY, PING_INTERVAL_MS,
    samples_at_rate,
};

const READ_TIMEOUT: Duration = Duration::from_millis(10);
const RECV_BUF_LEN: usize = 64 * 1024;
const POP_CHUNK: usize = 2048;
const EVENT_RING_CAPACITY: usize = 64;
const SEAT_UNKNOWN: u8 = 255;

fn seat_to_u8(seat: Option<u8>) -> u8 {
    seat.unwrap_or(SEAT_UNKNOWN)
}

fn seat_from_u8(value: u8) -> Option<u8> {
    (value != SEAT_UNKNOWN).then_some(value)
}

pub(crate) fn seat_conflict_message(seat: u8) -> String {
    format!(
        "Seat {seat} is already claimed by the peer. Choose a different --seat, or omit it to take a default seat."
    )
}

#[derive(Debug)]
pub(crate) enum NetworkError {
    Bind(std::io::Error),
    Config(std::io::Error),
}

impl NetworkError {
    pub(crate) fn message(&self) -> String {
        match self {
            NetworkError::Bind(err) => {
                format!("Could not bind the network socket: {err}. The port may already be in use.")
            }
            NetworkError::Config(err) => {
                format!("Could not configure the network socket: {err}.")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PeerEvent {
    Connected,
    Gone,
    Muted(bool),
    PeerSeat(Option<u8>),
}

#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) outbound_overflows: AtomicU64,
    pub(crate) playout_overflows: AtomicU64,
    pub(crate) malformed: AtomicU64,
    pub(crate) stale: AtomicU64,
}

struct PublishedState {
    connection: AtomicU8,
    peer_muted: AtomicBool,
    ever_gone: AtomicBool,
    own_seat: AtomicU8,
    peer_seat: AtomicU8,
    // Terminal loser verdict, polled by the app/headless loop; 255 = no conflict, never cleared.
    conflict_seat: AtomicU8,
    // Non-terminal winner marker for the peer row; clears on gone or a non-conflicting rebind.
    peer_conflict: AtomicBool,
}

impl Default for PublishedState {
    fn default() -> Self {
        Self {
            connection: AtomicU8::new(0),
            peer_muted: AtomicBool::new(false),
            ever_gone: AtomicBool::new(false),
            own_seat: AtomicU8::new(SEAT_UNKNOWN),
            peer_seat: AtomicU8::new(SEAT_UNKNOWN),
            conflict_seat: AtomicU8::new(SEAT_UNKNOWN),
            peer_conflict: AtomicBool::new(false),
        }
    }
}

fn connection_to_u8(connection: Connection) -> u8 {
    match connection {
        Connection::Waiting => 0,
        Connection::Connected => 1,
        Connection::Gone => 2,
    }
}

fn connection_from_u8(value: u8) -> Connection {
    match value {
        1 => Connection::Connected,
        2 => Connection::Gone,
        _ => Connection::Waiting,
    }
}

pub(crate) struct NetworkHandle {
    outbound: HeapProd<f32>,
    muted: Arc<AtomicBool>,
    counters: Arc<Counters>,
    underruns: Arc<AtomicU64>,
    events: HeapCons<PeerEvent>,
    state: Arc<PublishedState>,
    peer_addr: SocketAddr,
    #[allow(dead_code)]
    local_addr: SocketAddr,
    send_stopped: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NetworkHandle {
    pub(crate) fn push_samples(&mut self, samples: &[f32]) {
        let pushed = self.outbound.push_slice(samples);
        let dropped = samples.len() - pushed;
        if dropped > 0 {
            self.counters
                .outbound_overflows
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
    }

    pub(crate) fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    // Terminal: once set the thread flushes pending audio, then never sends another datagram.
    pub(crate) fn stop_sending(&self) {
        self.send_stopped.store(true, Ordering::Relaxed);
    }

    pub(crate) fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub(crate) fn connection(&self) -> Connection {
        connection_from_u8(self.state.connection.load(Ordering::Relaxed))
    }

    pub(crate) fn peer_muted(&self) -> bool {
        self.state.peer_muted.load(Ordering::Relaxed)
    }

    pub(crate) fn peer_ever_gone(&self) -> bool {
        self.state.ever_gone.load(Ordering::Relaxed)
    }

    pub(crate) fn own_seat(&self) -> Option<u8> {
        seat_from_u8(self.state.own_seat.load(Ordering::Relaxed))
    }

    pub(crate) fn peer_seat(&self) -> Option<u8> {
        seat_from_u8(self.state.peer_seat.load(Ordering::Relaxed))
    }

    pub(crate) fn seat_conflict(&self) -> Option<u8> {
        seat_from_u8(self.state.conflict_seat.load(Ordering::Relaxed))
    }

    pub(crate) fn peer_conflict(&self) -> bool {
        self.state.peer_conflict.load(Ordering::Relaxed)
    }

    pub(crate) fn drain_events(&mut self) -> Vec<PeerEvent> {
        let mut events = Vec::new();
        while let Some(event) = self.events.try_pop() {
            events.push(event);
        }
        events
    }

    pub(crate) fn outbound_overflows(&self) -> u64 {
        self.counters.outbound_overflows.load(Ordering::Relaxed)
    }

    pub(crate) fn playout_overflows(&self) -> u64 {
        self.counters.playout_overflows.load(Ordering::Relaxed)
    }

    pub(crate) fn malformed(&self) -> u64 {
        self.counters.malformed.load(Ordering::Relaxed)
    }

    pub(crate) fn stale(&self) -> u64 {
        self.counters.stale.load(Ordering::Relaxed)
    }

    pub(crate) fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub(crate) fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    #[allow(dead_code)]
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start(
    port: u16,
    peer: SocketAddr,
    capture_rate: u32,
    output_rate: u32,
    seat: Option<u8>,
    brirs: Brirs,
    playout: PlayoutProducer,
    reset: ResetControl,
    underruns: Arc<AtomicU64>,
) -> Result<NetworkHandle, NetworkError> {
    let socket = UdpSocket::bind(unspecified_addr(peer, port)).map_err(NetworkError::Bind)?;
    socket
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(NetworkError::Config)?;
    let local_addr = socket.local_addr().map_err(NetworkError::Config)?;
    let epoch = session_epoch();

    let (outbound_prod, outbound_cons) = HeapRb::<f32>::new(MIN_RING_CAPACITY).split();
    let (events_prod, events_cons) = HeapRb::<PeerEvent>::new(EVENT_RING_CAPACITY).split();
    let muted = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(Counters::default());
    let state = Arc::new(PublishedState::default());
    state.own_seat.store(seat_to_u8(seat), Ordering::Relaxed);
    let send_stopped = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let ingress = Ingress {
        session: Session::default(),
        resampler: StreamResampler::new(48_000, output_rate)
            .expect("wire rate supports output resampling"),
        decoder: codec::Decoder::new().expect("Opus decoder initialises"),
        output_rate,
        playout,
        reset,
        counters: counters.clone(),
        events: events_prod,
        state: state.clone(),
        decoded: Vec::new(),
        scratch: Vec::new(),
        accum: Vec::new(),
        centre: Convolver::new(brirs.centre().ir()),
        centre_l: Vec::new(),
        centre_r: Vec::new(),
        spatial: None,
        spatial_l: Vec::new(),
        spatial_r: Vec::new(),
        fade: None,
        fade_frames: crossfade_frames(output_rate),
        brirs,
        quintets: Vec::new(),
        own_epoch: epoch,
        own_port: local_addr.port(),
        peer_port: peer.port(),
        own_seat: seat,
        bound_epoch: None,
        peer_seat: None,
    };

    let thread = std::thread::spawn({
        let muted = muted.clone();
        let send_stopped = send_stopped.clone();
        let stop = stop.clone();
        move || {
            run(
                socket,
                peer,
                epoch,
                capture_rate,
                outbound_cons,
                muted,
                send_stopped,
                stop,
                ingress,
            )
        }
    });

    Ok(NetworkHandle {
        outbound: outbound_prod,
        muted,
        counters,
        underruns,
        events: events_cons,
        state,
        peer_addr: peer,
        local_addr,
        send_stopped,
        stop,
        thread: Some(thread),
    })
}

fn unspecified_addr(peer: SocketAddr, port: u16) -> SocketAddr {
    match peer {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
    }
}

fn session_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn run(
    socket: UdpSocket,
    peer: SocketAddr,
    epoch: u64,
    capture_rate: u32,
    mut outbound: HeapCons<f32>,
    muted: Arc<AtomicBool>,
    send_stopped: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    mut ingress: Ingress,
) {
    let mut buf = vec![0u8; RECV_BUF_LEN];
    let mut pop = vec![0.0f32; POP_CHUNK];
    let mut accum: Vec<f32> = Vec::new();
    let mut resampler =
        StreamResampler::new(capture_rate, 48_000).expect("capture rate supports send resampling");
    let mut encoder = codec::Encoder::new().expect("Opus encoder initialises");
    let frame_len = samples_at_rate(AUDIO_FRAME_MS, 48_000);
    let ping_interval = Duration::from_millis(PING_INTERVAL_MS);
    let mut audio_seq: u64 = 0;
    let mut ping_seq: u64 = 0;
    let mut last_ping: Option<Instant> = None;
    let mut last_pinged_mute = false;
    let mut last_pinged_seat: Option<u8> = None;
    let mut prev_muted = false;
    let mut send_flushed = false;

    loop {
        let datagram = match socket.recv_from(&mut buf) {
            Ok((len, src)) => (src == peer).then_some(len),
            Err(ref err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                None
            }
            Err(_) => None,
        };
        let now = Instant::now();
        ingress.step(now, datagram.map(|len| &buf[..len]));
        let own_seat = ingress.own_seat();

        let send_stopped_now = send_stopped.load(Ordering::Relaxed);
        if send_stopped_now && !send_flushed {
            loop {
                let popped = outbound.pop_slice(&mut pop);
                resampler.push(&pop[..popped], &mut accum);
                if popped < pop.len() {
                    break;
                }
            }
            resampler.flush(&mut accum);

            let muted_now = muted.load(Ordering::Relaxed);
            if muted_now {
                accum.clear();
            } else {
                if !accum.is_empty() && (last_ping.is_none() || own_seat != last_pinged_seat) {
                    let packet = encode_ping(epoch, ping_seq, muted_now, own_seat);
                    ping_seq += 1;
                    let _ = socket.send_to(&packet, peer);
                    last_ping = Some(now);
                    last_pinged_mute = muted_now;
                    last_pinged_seat = own_seat;
                }
                while accum.len() >= frame_len {
                    let payload = encoder
                        .encode(&accum[..frame_len])
                        .expect("a canonical frame encodes");
                    let packet = encode_audio(epoch, audio_seq, payload);
                    audio_seq += 1;
                    let _ = socket.send_to(&packet, peer);
                    accum.drain(..frame_len);
                }
                if !accum.is_empty() {
                    accum.resize(frame_len, 0.0);
                    let payload = encoder.encode(&accum).expect("a canonical frame encodes");
                    let packet = encode_audio(epoch, audio_seq, payload);
                    let _ = socket.send_to(&packet, peer);
                    accum.clear();
                }
            }
            send_flushed = true;
        } else if !send_stopped_now {
            // Ping before audio: the startup ping (and every seat claim) must precede any audio
            // datagram on the wire.
            let muted_now = muted.load(Ordering::Relaxed);
            // Re-checked: a stop-sending signal arriving after the outer guard must still
            // suppress this ping - the stop is terminal after its one audio flush.
            if (muted_now != last_pinged_mute
                || own_seat != last_pinged_seat
                || last_ping.is_none_or(|last| now.duration_since(last) >= ping_interval))
                && !send_stopped.load(Ordering::Relaxed)
            {
                let packet = encode_ping(epoch, ping_seq, muted_now, own_seat);
                ping_seq += 1;
                let _ = socket.send_to(&packet, peer);
                last_ping = Some(now);
                last_pinged_mute = muted_now;
                last_pinged_seat = own_seat;
            }

            let muted_now = muted.load(Ordering::Relaxed);
            if muted_now && !prev_muted {
                accum.clear();
                resampler = StreamResampler::new(capture_rate, 48_000)
                    .expect("capture rate supports send resampling");
            }
            prev_muted = muted_now;

            loop {
                let popped = outbound.pop_slice(&mut pop);
                resampler.push(&pop[..popped], &mut accum);
                if popped < pop.len() {
                    break;
                }
            }
            while accum.len() >= frame_len {
                // Re-read per frame: a backlog must not flush on a stale snapshot
                // after [m] or a stop-sending signal.
                if send_stopped.load(Ordering::Relaxed) {
                    break;
                }
                if !muted.load(Ordering::Relaxed) {
                    let payload = encoder
                        .encode(&accum[..frame_len])
                        .expect("a canonical frame encodes");
                    let packet = encode_audio(epoch, audio_seq, payload);
                    audio_seq += 1;
                    let _ = socket.send_to(&packet, peer);
                }
                accum.drain(..frame_len);
            }
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }
    }
}

struct Ingress {
    session: Session,
    resampler: StreamResampler,
    decoder: codec::Decoder,
    output_rate: u32,
    playout: PlayoutProducer,
    reset: ResetControl,
    counters: Arc<Counters>,
    events: HeapProd<PeerEvent>,
    state: Arc<PublishedState>,
    decoded: Vec<f32>,
    scratch: Vec<f32>,
    accum: Vec<f32>,
    brirs: Brirs,
    centre: Convolver,
    centre_l: Vec<f32>,
    centre_r: Vec<f32>,
    spatial: Option<Convolver>,
    spatial_l: Vec<f32>,
    spatial_r: Vec<f32>,
    fade: Option<usize>,
    fade_frames: usize,
    quintets: Vec<[f32; 5]>,
    own_epoch: u64,
    own_port: u16,
    peer_port: u16,
    own_seat: Option<u8>,
    bound_epoch: Option<u64>,
    peer_seat: Option<u8>,
}

impl Ingress {
    fn own_seat(&self) -> Option<u8> {
        self.own_seat
    }

    fn step(&mut self, now: Instant, datagram: Option<&[u8]>) {
        // Time advances before admission, so a packet at the timeout boundary sees gone
        // and takes the adoption path instead of being dropped as stale.
        let gone = self.session.poll(now);
        self.publish(gone, None);
        if let Some(bytes) = datagram {
            match decode(bytes) {
                None => {
                    self.counters.malformed.fetch_add(1, Ordering::Relaxed);
                }
                Some(packet @ Packet::Ping { .. }) => {
                    let outcome = self.session.apply(&packet, now);
                    match outcome.verdict {
                        Verdict::Stale => {
                            self.counters.stale.fetch_add(1, Ordering::Relaxed);
                        }
                        Verdict::Accepted => self.accept(&packet, outcome.reset),
                    }
                    self.publish(outcome.transition, outcome.mute);
                }
                Some(packet @ Packet::Audio { .. }) => {
                    let outcome = self.session.classify(&packet);
                    match outcome.verdict {
                        Verdict::Stale => {
                            self.counters.stale.fetch_add(1, Ordering::Relaxed);
                        }
                        Verdict::Accepted => {
                            let Packet::Audio { payload, .. } = &packet else {
                                unreachable!()
                            };
                            if !self.decode_audio(payload, outcome.reset) {
                                return;
                            }
                            let committed = self.session.apply(&packet, now);
                            debug_assert_eq!(committed, outcome);
                            self.accept(&packet, committed.reset);
                            self.publish(committed.transition, committed.mute);
                        }
                    }
                }
            }
        }
    }

    fn decode_audio(&mut self, payload: &[u8], reset: bool) -> bool {
        self.decoded.clear();
        if reset {
            let mut decoder = codec::Decoder::new().expect("Opus decoder initialises");
            match decoder.decode(payload) {
                Ok(samples) => self.decoded.extend_from_slice(samples),
                Err(_) => {
                    self.counters.malformed.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
            }
            self.decoder = decoder;
        } else {
            match self.decoder.decode(payload) {
                Ok(samples) => self.decoded.extend_from_slice(samples),
                Err(_) => {
                    self.counters.malformed.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
            }
        }
        true
    }

    fn accept(&mut self, packet: &Packet, reset: bool) {
        if reset {
            self.reset.bump();
            if matches!(packet, Packet::Ping { .. }) {
                self.decoder.reset().expect("Opus decoder resets");
            }
            self.resampler = StreamResampler::new(48_000, self.output_rate)
                .expect("wire rate supports output resampling");
            self.accum.clear();
            self.centre.reset();
            self.spatial = None;
            self.fade = None;
        }

        let epoch = match packet {
            Packet::Audio { epoch, .. } | Packet::Ping { epoch, .. } => *epoch,
        };
        // The peer seat binds to the adopted epoch value, not to reset events: a different epoch
        // clears the binding (audio carries the epoch too), an equal-epoch gone/recovery keeps it.
        if self.bound_epoch != Some(epoch) {
            self.bound_epoch = Some(epoch);
            self.set_peer_seat(None);
        }
        if let Packet::Ping { seat, .. } = packet {
            if self.own_seat.is_none() {
                self.resolve_own_seat(epoch, *seat);
            }
            if let Some(claim) = seat
                && self.peer_seat.is_none()
            {
                self.set_peer_seat(Some(*claim));
                self.evaluate_conflict(epoch, *claim);
            }
        }

        let Packet::Audio { .. } = packet else {
            self.engage_spatial();
            return;
        };
        self.scratch.clear();
        self.resampler.push(&self.decoded, &mut self.scratch);
        self.engage_spatial();
        self.accum.extend_from_slice(&self.scratch);

        // Keep the sub-partition tail so all lanes stay aligned.
        let block_len = self.accum.len() / CONVOLVE_PARTITION_LEN * CONVOLVE_PARTITION_LEN;
        if block_len == 0 {
            return;
        }
        self.centre_l.resize(block_len, 0.0);
        self.centre_r.resize(block_len, 0.0);
        self.centre.process(
            &self.accum[..block_len],
            &mut self.centre_l,
            &mut self.centre_r,
        );

        let spatial_engaged = self.spatial.is_some();
        if let Some(spatial) = &mut self.spatial {
            self.spatial_l.resize(block_len, 0.0);
            self.spatial_r.resize(block_len, 0.0);
            spatial.process(
                &self.accum[..block_len],
                &mut self.spatial_l,
                &mut self.spatial_r,
            );
        }

        self.quintets.clear();
        let n = self.fade_frames;
        for i in 0..block_len {
            // Centred lanes carry the unit-energy IR output; the dry lane carries the 1/√2
            // calibration. The spatial lanes copy the dry value until a seat filter engages, then
            // crossfade to it once over the fade window.
            let dry = self.accum[i] * DRY_LANE_SCALE;
            let (spatial_l, spatial_r) = if spatial_engaged {
                match self.fade {
                    Some(pos) => {
                        let w = (pos + 1) as f32 / n as f32;
                        (
                            dry * (1.0 - w) + self.spatial_l[i] * w,
                            dry * (1.0 - w) + self.spatial_r[i] * w,
                        )
                    }
                    None => (self.spatial_l[i], self.spatial_r[i]),
                }
            } else {
                (dry, dry)
            };
            if let Some(pos) = &mut self.fade {
                *pos += 1;
                if *pos >= n {
                    self.fade = None;
                }
            }
            self.quintets.push([
                dry,
                self.centre_l[i],
                self.centre_r[i],
                spatial_l,
                spatial_r,
            ]);
        }
        let pushed = self.playout.push_slice(&self.quintets);
        let dropped = self.quintets.len() - pushed;
        if dropped > 0 {
            self.counters
                .playout_overflows
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
        self.accum.drain(..block_len);
    }

    // The default seat resolves once, on the first accepted ping while unclaimed. The lower
    // (epoch, port) key takes seat 0, the higher seat 1 (an exact tie takes 1); a peer claim
    // equal to the derived candidate pushes us to the other of {0, 1}.
    fn resolve_own_seat(&mut self, peer_epoch: u64, peer_claim: Option<u8>) {
        let local_key = (self.own_epoch, self.own_port);
        let peer_key = (peer_epoch, self.peer_port);
        let candidate = if local_key < peer_key { 0 } else { 1 };
        let seat = if peer_claim == Some(candidate) {
            1 - candidate
        } else {
            candidate
        };
        self.own_seat = Some(seat);
        self.state.own_seat.store(seat, Ordering::Relaxed);
    }

    // Both seats known and distinct: build the seat filter once and crossfade it in from the
    // dry copy - the only mid-stream filter transition. Equal claims are a collision (Task 8
    // exits); the own != peer guard keeps relative_azimuth from asserting and the lanes on the
    // dry copy meanwhile.
    fn engage_spatial(&mut self) {
        if self.spatial.is_none()
            && let Some(own) = self.own_seat
            && let Some(peer) = self.peer_seat
            && own != peer
        {
            let convolver = Convolver::new(self.brirs.seat_for(relative_azimuth(own, peer)).ir());
            self.spatial = Some(convolver);
            self.fade = Some(0);
        }
    }

    // A fresh binding claim equal to the resolved/explicit own seat is a collision. Only fresh
    // bindings reach here (an ignored same-epoch claim never re-evaluates), so a verdict/marker is
    // set exactly once per binding. The ordering-key loser (higher or exactly-equal key) stores a
    // terminal verdict; the lower-key winner sets the non-terminal marker. A non-conflicting
    // binding clears the marker.
    fn evaluate_conflict(&mut self, peer_epoch: u64, claim: u8) {
        let Some(own) = self.own_seat else {
            return;
        };
        if claim != own {
            self.state.peer_conflict.store(false, Ordering::Relaxed);
            return;
        }
        let local_key = (self.own_epoch, self.own_port);
        let peer_key = (peer_epoch, self.peer_port);
        if local_key < peer_key {
            self.state.peer_conflict.store(true, Ordering::Relaxed);
        } else {
            self.state.conflict_seat.store(own, Ordering::Relaxed);
        }
    }

    fn set_peer_seat(&mut self, seat: Option<u8>) {
        if self.peer_seat == seat {
            return;
        }
        self.peer_seat = seat;
        self.state
            .peer_seat
            .store(seat_to_u8(seat), Ordering::Relaxed);
        let _ = self.events.try_push(PeerEvent::PeerSeat(seat));
    }

    // The event ring is best-effort edge notification; each state atomic is stored BEFORE its
    // event is pushed, so a consumer that drains a gone event then polls can never read a stale
    // connected and fabricate a reconnect. On overflow the atomics still converge to the latest
    // state, so consumers derive current state from those.
    fn publish(&mut self, transition: Option<Transition>, mute: Option<bool>) {
        if let Some(transition) = transition {
            let (event, connection) = match transition {
                Transition::Connected => (PeerEvent::Connected, Connection::Connected),
                Transition::Gone => (PeerEvent::Gone, Connection::Gone),
            };
            self.state
                .connection
                .store(connection_to_u8(connection), Ordering::Relaxed);
            if transition == Transition::Gone {
                self.state.ever_gone.store(true, Ordering::Relaxed);
                self.state.peer_conflict.store(false, Ordering::Relaxed);
            }
            let _ = self.events.try_push(event);
        }
        if let Some(muted) = mute {
            self.state.peer_muted.store(muted, Ordering::Relaxed);
            let _ = self.events.try_push(PeerEvent::Muted(muted));
        }
    }
}

#[cfg(test)]
pub(crate) struct TestHandleRig {
    pub(crate) outbound: HeapCons<f32>,
    pub(crate) events: HeapProd<PeerEvent>,
    state: Arc<PublishedState>,
}

#[cfg(test)]
impl TestHandleRig {
    pub(crate) fn set_connection(&self, connection: Connection) {
        self.state
            .connection
            .store(connection_to_u8(connection), Ordering::Relaxed);
        if connection == Connection::Gone {
            self.state.ever_gone.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn set_peer_muted(&self, muted: bool) {
        self.state.peer_muted.store(muted, Ordering::Relaxed);
    }

    pub(crate) fn set_seat_conflict(&self, seat: u8) {
        self.state.conflict_seat.store(seat, Ordering::Relaxed);
    }

    pub(crate) fn set_own_seat(&self, seat: u8) {
        self.state.own_seat.store(seat, Ordering::Relaxed);
    }

    pub(crate) fn set_peer_seat(&self, seat: u8) {
        self.state.peer_seat.store(seat, Ordering::Relaxed);
    }

    pub(crate) fn set_peer_conflict(&self, conflict: bool) {
        self.state.peer_conflict.store(conflict, Ordering::Relaxed);
    }
}

// A handle with no live thread draining its rings, so app-loop tests can inspect the
// outbound ring, feed the event ring, and set the published atomics directly.
#[cfg(test)]
pub(crate) fn test_handle(outbound_capacity: usize) -> (NetworkHandle, TestHandleRig) {
    let (outbound_prod, outbound_cons) = HeapRb::<f32>::new(outbound_capacity).split();
    let (events_prod, events_cons) = HeapRb::<PeerEvent>::new(EVENT_RING_CAPACITY).split();
    let state = Arc::new(PublishedState::default());
    let handle = NetworkHandle {
        outbound: outbound_prod,
        muted: Arc::new(AtomicBool::new(false)),
        counters: Arc::new(Counters::default()),
        underruns: Arc::new(AtomicU64::new(0)),
        events: events_cons,
        state: state.clone(),
        peer_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        local_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        send_stopped: Arc::new(AtomicBool::new(false)),
        stop: Arc::new(AtomicBool::new(false)),
        thread: None,
    };
    let rig = TestHandleRig {
        outbound: outbound_cons,
        events: events_prod,
        state,
    };
    (handle, rig)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::codec::{Decoder, Encoder};
    use crate::audio::playback::{LiveCore, crossfade_frames, live_core};
    use crate::seat::{Direction, relative_azimuth};
    use crate::tuning::{PEER_TIMEOUT_MS, PLAYOUT_RING_MS};
    use ringbuf::traits::Observer;

    struct AudioSender {
        encoder: Encoder,
    }

    impl AudioSender {
        fn new() -> Self {
            Self {
                encoder: Encoder::new().unwrap(),
            }
        }

        fn packet(&mut self, epoch: u64, sequence: u64, frame: &[f32]) -> Vec<u8> {
            assert_eq!(frame.len(), 480, "tests send canonical 10 ms frames");
            let payload = self.encoder.encode(frame).unwrap();
            encode_audio(epoch, sequence, payload)
        }

        fn packet_and_decode(
            &mut self,
            decoder: &mut Decoder,
            epoch: u64,
            sequence: u64,
            frame: &[f32],
        ) -> (Vec<u8>, Vec<f32>) {
            let packet = self.packet(epoch, sequence, frame);
            let Packet::Audio { payload, .. } = decode(&packet).unwrap() else {
                unreachable!()
            };
            let decoded = decoder.decode(&payload).unwrap().to_vec();
            (packet, decoded)
        }
    }

    fn send_audio_frames(
        sender: &mut AudioSender,
        reference: &mut Decoder,
        ingress: &mut Ingress,
        now: Instant,
        epoch: u64,
        first_sequence: u64,
        input: &[f32],
    ) -> Vec<f32> {
        assert!(input.len().is_multiple_of(480));
        let mut decoded = Vec::with_capacity(input.len());
        for (index, frame) in input.chunks_exact(480).enumerate() {
            let (packet, samples) =
                sender.packet_and_decode(reference, epoch, first_sequence + index as u64, frame);
            decoded.extend_from_slice(&samples);
            ingress.step(now, Some(&packet));
        }
        decoded
    }

    // The dry lane carries the ingress calibration.
    fn scaled(values: &[f32]) -> Vec<f32> {
        values.iter().map(|&v| v * DRY_LANE_SCALE).collect()
    }

    fn noise(seed: u64, len: usize) -> Vec<f32> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
            })
            .collect()
    }

    fn reset_control() -> ResetControl {
        // ResetControl has no standalone constructor; a live core mints one paired with a
        // renderer the step tests don't need.
        live_core(48_000, 1, 1, 1, 1).reset
    }

    fn make_ingress(
        output_rate: u32,
        playout: PlayoutProducer,
        reset: ResetControl,
    ) -> (
        Ingress,
        HeapCons<PeerEvent>,
        Arc<Counters>,
        Arc<PublishedState>,
    ) {
        make_seated_ingress(output_rate, playout, reset, 0, 0, 0, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_seated_ingress(
        output_rate: u32,
        playout: PlayoutProducer,
        reset: ResetControl,
        own_epoch: u64,
        own_port: u16,
        peer_port: u16,
        own_seat: Option<u8>,
    ) -> (
        Ingress,
        HeapCons<PeerEvent>,
        Arc<Counters>,
        Arc<PublishedState>,
    ) {
        let counters = Arc::new(Counters::default());
        let state = Arc::new(PublishedState::default());
        state
            .own_seat
            .store(seat_to_u8(own_seat), Ordering::Relaxed);
        let (events, events_cons) = HeapRb::<PeerEvent>::new(EVENT_RING_CAPACITY).split();
        let brirs = Brirs::prepare(output_rate).unwrap();
        let ingress = Ingress {
            session: Session::default(),
            resampler: StreamResampler::new(48_000, output_rate).unwrap(),
            decoder: codec::Decoder::new().unwrap(),
            output_rate,
            playout,
            reset,
            counters: counters.clone(),
            events,
            state: state.clone(),
            decoded: Vec::new(),
            scratch: Vec::new(),
            accum: Vec::new(),
            centre: Convolver::new(brirs.centre().ir()),
            centre_l: Vec::new(),
            centre_r: Vec::new(),
            spatial: None,
            spatial_l: Vec::new(),
            spatial_r: Vec::new(),
            fade: None,
            fade_frames: crossfade_frames(output_rate),
            brirs,
            quintets: Vec::new(),
            own_epoch,
            own_port,
            peer_port,
            own_seat,
            bound_epoch: None,
            peer_seat: None,
        };
        (ingress, events_cons, counters, state)
    }

    fn drain_playout(playout: &mut HeapCons<[f32; 5]>) -> Vec<f32> {
        let mut out = Vec::new();
        while let Some(quintet) = playout.try_pop() {
            out.push(quintet[0]);
        }
        out
    }

    fn count_gone(events: &mut HeapCons<PeerEvent>) -> usize {
        let mut gone = 0;
        while let Some(event) = events.try_pop() {
            if event == PeerEvent::Gone {
                gone += 1;
            }
        }
        gone
    }

    #[test]
    fn malformed_datagram_counts_and_never_refreshes_liveness() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, mut events, counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        ingress.step(t0, Some(&encode_ping(100, 0, false, None)));
        let malformed = [3u8, 9]; // known version, unknown type

        ingress.step(t0 + timeout / 2, Some(&malformed));
        ingress.step(t0 + timeout, Some(&malformed));
        ingress.step(t0 + timeout * 2, Some(&malformed));

        assert_eq!(counters.malformed.load(Ordering::Relaxed), 3);
        assert_eq!(drain_playout(&mut playout).len(), 0);
        assert_eq!(
            count_gone(&mut events),
            1,
            "malformed traffic yields one gone"
        );
    }

    #[test]
    fn malformed_opus_while_waiting_does_not_connect() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, mut events, counters, state) =
            make_ingress(48_000, playout_prod, reset_control());
        let garbage = encode_audio(100, 0, &[0b0000_0001, 0xff]);

        ingress.step(Instant::now(), Some(&garbage));

        assert_eq!(counters.malformed.load(Ordering::Relaxed), 1);
        assert_eq!(ingress.session.connection(), Connection::Waiting);
        assert_eq!(
            connection_from_u8(state.connection.load(Ordering::Relaxed)),
            Connection::Waiting
        );
        assert!(
            events.try_pop().is_none(),
            "no connected event is published"
        );
        assert!(drain_playout(&mut playout).is_empty());
    }

    #[test]
    fn malformed_opus_does_not_refresh_liveness() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, mut events, counters, state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);
        ingress.step(t0, Some(&encode_ping(100, 0, false, None)));
        assert_eq!(events.try_pop(), Some(PeerEvent::Connected));

        let garbage = encode_audio(100, 0, &[0b0000_0001, 0xff]);
        for elapsed in [
            timeout / 3,
            timeout * 2 / 3,
            timeout - Duration::from_millis(1),
        ] {
            ingress.step(t0 + elapsed, Some(&garbage));
        }
        ingress.step(t0 + timeout, Some(&garbage));

        assert_eq!(counters.malformed.load(Ordering::Relaxed), 4);
        assert_eq!(events.try_pop(), Some(PeerEvent::Gone));
        assert!(events.try_pop().is_none());
        assert_eq!(
            connection_from_u8(state.connection.load(Ordering::Relaxed)),
            Connection::Gone
        );
    }

    #[test]
    fn malformed_audio_does_not_advance_sequence_or_disturb_audio_state() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(2048).split();
        let (mut ingress, _events, counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let now = Instant::now();
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let (first, mut decoded) =
            sender.packet_and_decode(&mut reference, 100, 0, &tone(480, 0.03, 0.4));
        ingress.step(now, Some(&first));
        drain_playout(&mut playout);

        let garbage = encode_audio(100, 1, &[0b0000_0001, 0xff]);
        ingress.step(now, Some(&garbage));
        assert_eq!(counters.malformed.load(Ordering::Relaxed), 1);
        assert!(drain_playout(&mut playout).is_empty());

        let (second, second_decoded) =
            sender.packet_and_decode(&mut reference, 100, 1, &tone(480, 0.05, 0.4));
        decoded.extend_from_slice(&second_decoded);
        ingress.step(now, Some(&second));
        assert_eq!(
            drain_playout(&mut playout),
            scaled(&decoded[448..]),
            "the decoder, accumulator, and convolvers continue across malformed payloads"
        );
    }

    #[test]
    fn malformed_higher_epoch_audio_leaves_the_live_stream_untouched() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            1_000,
            5_000,
            5_000,
            Some(0),
        );
        let now = Instant::now();
        ingress.step(now, Some(&encode_ping(100, 0, false, Some(2))));

        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let (first, mut decoded) =
            sender.packet_and_decode(&mut reference, 100, 0, &tone(480, 0.03, 0.4));
        ingress.step(now, Some(&first));
        assert_eq!(drain_playout(&mut playout), scaled(&decoded[..448]));

        let reset_before = ingress.reset.generation();
        let fade_before = ingress.fade;
        let garbage = encode_audio(200, 0, &[0b0000_0001, 0xff]);
        ingress.step(now, Some(&garbage));

        assert_eq!(counters.malformed.load(Ordering::Relaxed), 1);
        assert_eq!(ingress.reset.generation(), reset_before);
        assert_eq!(ingress.bound_epoch, Some(100));
        assert_eq!(ingress.peer_seat, Some(2));
        assert!(ingress.spatial.is_some());
        assert_eq!(ingress.fade, fade_before);

        let (second, second_decoded) =
            sender.packet_and_decode(&mut reference, 100, 1, &tone(480, 0.05, 0.4));
        decoded.extend_from_slice(&second_decoded);
        ingress.step(now, Some(&second));
        assert_eq!(
            drain_playout(&mut playout),
            scaled(&decoded[448..]),
            "the live decoder and stream continue on the original epoch"
        );
    }

    #[test]
    fn stale_datagram_counts_and_adds_no_playout() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();

        let first: Vec<f32> = (0..480).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        let (packet, decoded) = sender.packet_and_decode(&mut reference, 100, 5, &first);
        ingress.step(t0, Some(&packet));
        assert_eq!(drain_playout(&mut playout), scaled(&decoded[..448]));

        let stale = sender.packet(100, 5, &[0.4; 480]);
        ingress.step(t0, Some(&stale));
        assert_eq!(counters.stale.load(Ordering::Relaxed), 1);
        assert!(drain_playout(&mut playout).is_empty());
    }

    #[test]
    fn higher_epoch_resets_the_decoder_and_resampler() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let mut old_sender = AudioSender::new();
        let old = old_sender.packet(100, 0, &tone(480, 0.05, 0.4));
        ingress.step(t0, Some(&old));
        let before = ingress.reset.generation();
        drain_playout(&mut playout);

        let mut fresh_sender = AudioSender::new();
        let mut virgin_decoder = Decoder::new().unwrap();
        let (fresh, decoded) =
            fresh_sender.packet_and_decode(&mut virgin_decoder, 200, 0, &tone(480, 0.03, 0.3));
        ingress.step(t0, Some(&fresh));

        assert_eq!(ingress.reset.generation(), before + 1);
        assert_eq!(
            drain_playout(&mut playout),
            scaled(&decoded[..448]),
            "fresh-epoch audio follows a virgin decoder and resampler trajectory"
        );
    }

    #[test]
    fn full_playout_ring_drops_newest_and_counts() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(4).split();
        let (mut ingress, _events, counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let packet = AudioSender::new().packet(1, 0, &[0.5; 480]);

        ingress.step(Instant::now(), Some(&packet));

        assert_eq!(counters.playout_overflows.load(Ordering::Relaxed), 444);
    }

    #[test]
    fn sustained_stream_resamples_wire_audio_to_a_44_1_khz_output() {
        let (playout_prod, playout) = HeapRb::<[f32; 5]>::new(1 << 17).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(44_100, playout_prod, reset_control());
        let t0 = Instant::now();
        let mut sender = AudioSender::new();
        let frame = vec![0.1f32; 480];
        for seq in 0..100 {
            let packet = sender.packet(100, seq, &frame);
            ingress.step(t0, Some(&packet));
        }

        let total = playout.occupied_len();
        let expected: usize = 100 * 480 * 44_100 / 48_000;
        assert!(
            expected.abs_diff(total) <= 1500,
            "expected ~{expected} resampled samples, got {total}"
        );
    }

    #[test]
    fn forward_sequence_gap_compacts_without_silence() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(2048).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();

        let a = tone(480, 0.01, 0.4);
        let b = tone(480, 0.03, 0.4);
        let (packet_a, mut expected) = sender.packet_and_decode(&mut reference, 1, 0, &a);
        let (packet_b, decoded_b) = sender.packet_and_decode(&mut reference, 1, 2, &b);
        expected.extend_from_slice(&decoded_b);
        ingress.step(t0, Some(&packet_a));
        ingress.step(t0, Some(&packet_b));

        assert_eq!(
            drain_playout(&mut playout),
            scaled(&expected),
            "the gap compacts; no silence is inserted for the missing sequence"
        );
    }

    type Lanes = (Vec<f32>, Vec<f32>, Vec<f32>, Vec<f32>, Vec<f32>);

    fn drain_lanes(playout: &mut HeapCons<[f32; 5]>) -> Lanes {
        let mut dry = Vec::new();
        let mut cl = Vec::new();
        let mut cr = Vec::new();
        let mut sl = Vec::new();
        let mut sr = Vec::new();
        while let Some(q) = playout.try_pop() {
            dry.push(q[0]);
            cl.push(q[1]);
            cr.push(q[2]);
            sl.push(q[3]);
            sr.push(q[4]);
        }
        (dry, cl, cr, sl, sr)
    }

    fn centre_oracle(input: &[f32]) -> (Vec<f32>, Vec<f32>) {
        let brirs = Brirs::prepare(48_000).unwrap();
        let mut conv = Convolver::new(brirs.centre().ir());
        let mut left = vec![0.0f32; input.len()];
        let mut right = vec![0.0f32; input.len()];
        conv.process(input, &mut left, &mut right);
        (left, right)
    }

    // A fresh reference convolver for a seat direction, fed the input in the same partition-aligned
    // chunking the ingress emits so the spatial lane compares bit-for-bit.
    fn seat_reference(direction: Direction, chunks: &[&[f32]]) -> (Vec<f32>, Vec<f32>) {
        let brirs = Brirs::prepare(48_000).unwrap();
        let mut conv = Convolver::new(brirs.seat_for(direction).ir());
        let mut left = Vec::new();
        let mut right = Vec::new();
        for chunk in chunks {
            let mut l = vec![0.0f32; chunk.len()];
            let mut r = vec![0.0f32; chunk.len()];
            conv.process(chunk, &mut l, &mut r);
            left.extend_from_slice(&l);
            right.extend_from_slice(&r);
        }
        (left, right)
    }

    #[test]
    fn centred_lanes_match_a_fresh_centre_convolver() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let raw = tone(480, 0.05, 0.5);
        let (packet, decoded) = sender.packet_and_decode(&mut reference, 100, 0, &raw);
        ingress.step(Instant::now(), Some(&packet));

        let (dry, cl, cr, _sl, _sr) = drain_lanes(&mut playout);
        let emitted = &decoded[..448];
        assert_eq!(dry.len(), emitted.len());
        let (oracle_l, oracle_r) = centre_oracle(emitted);
        assert_eq!(
            cl, oracle_l,
            "centred left lane is the centre convolver output"
        );
        assert_eq!(
            cr, oracle_r,
            "centred right lane is the centre convolver output"
        );
        assert_ne!(cl, dry, "the centred lane is not a copy of the dry lane");
    }

    #[test]
    fn spatial_lanes_copy_the_dry_lane() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let packet = AudioSender::new().packet(100, 0, &tone(480, 0.1, 0.4));
        ingress.step(Instant::now(), Some(&packet));

        let (dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);
        assert!(!dry.is_empty(), "frames were pushed");
        assert_eq!(sl, dry, "spatial left copies the dry lane");
        assert_eq!(sr, dry, "spatial right copies the dry lane");
    }

    #[test]
    fn canonical_frames_preserve_sub_partition_tails_with_lanes_in_step() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let mut decoded = Vec::new();
        let mut dry_out = Vec::new();

        for seq in 0..4 {
            let frame = tone(480, 0.01 * (seq + 1) as f32, 0.5);
            let (packet, samples) =
                sender.packet_and_decode(&mut reference, 100, seq as u64, &frame);
            decoded.extend_from_slice(&samples);
            ingress.step(t0, Some(&packet));

            let (dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);
            assert_eq!(sl, dry, "spatial left stays in step");
            assert_eq!(sr, dry, "spatial right stays in step");
            dry_out.extend_from_slice(&dry);
            let expected = decoded.len() / CONVOLVE_PARTITION_LEN * CONVOLVE_PARTITION_LEN;
            assert_eq!(dry_out.len(), expected);
        }
        assert_eq!(dry_out, scaled(&decoded[..dry_out.len()]));
    }

    #[test]
    fn broadband_lane_energies_match_within_tolerance() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 20).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());

        let raw = noise(0xABCD_1234, 480 * 200);
        let t0 = Instant::now();
        let mut sender = AudioSender::new();
        for (seq, frame) in raw.chunks_exact(480).enumerate() {
            let packet = sender.packet(100, seq as u64, frame);
            ingress.step(t0, Some(&packet));
        }

        let (dry, cl, cr, _sl, _sr) = drain_lanes(&mut playout);
        let dry_energy: f64 = dry.iter().map(|&d| 2.0 * f64::from(d) * f64::from(d)).sum();
        let centred_energy: f64 = cl
            .iter()
            .zip(&cr)
            .map(|(&l, &r)| f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r))
            .sum();
        let ratio = dry_energy / centred_energy;
        assert!(
            (0.8..=1.25).contains(&ratio),
            "dry/centred broadband energy ratio {ratio}"
        );
    }

    #[test]
    fn reset_clears_the_accumulator_and_convolver_history() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let old = AudioSender::new().packet(100, 0, &[0.9; 480]);
        ingress.step(t0, Some(&old));
        assert_eq!(drain_playout(&mut playout).len(), 448);

        let mut fresh_sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let (fresh, decoded) =
            fresh_sender.packet_and_decode(&mut reference, 200, 0, &tone(480, 0.03, 0.3));
        ingress.step(t0, Some(&fresh));

        let (dry, cl, cr, _sl, _sr) = drain_lanes(&mut playout);
        let emitted = &decoded[..448];
        assert_eq!(dry, scaled(emitted), "the old remainder never leaks");
        let (oracle_l, oracle_r) = centre_oracle(emitted);
        assert_eq!(cl, oracle_l, "no convolver tail survives the reset");
        assert_eq!(cr, oracle_r, "no convolver tail survives the reset");
    }

    #[test]
    fn a_packet_at_the_timeout_boundary_takes_the_adoption_path() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, mut events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        let first = AudioSender::new().packet(100, 9, &[0.1; 480]);
        ingress.step(t0, Some(&first));
        drain_playout(&mut playout);

        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let (late, decoded) = sender.packet_and_decode(&mut reference, 50, 0, &[0.7; 480]);
        ingress.step(t0 + timeout, Some(&late));
        assert_eq!(
            drain_playout(&mut playout),
            scaled(&decoded[..448]),
            "the late lower-epoch packet is adopted, not dropped as stale"
        );
        let seen: Vec<PeerEvent> = std::iter::from_fn(|| events.try_pop()).collect();
        assert_eq!(
            seen,
            vec![PeerEvent::Connected, PeerEvent::Gone, PeerEvent::Connected],
            "gone fires before the adoption reconnects"
        );
    }

    #[test]
    fn gone_stores_the_state_atomic_before_the_event() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, mut events, _counters, state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        ingress.step(t0, Some(&encode_ping(100, 0, false, None)));
        drain_playout(&mut playout);
        let _ = events.try_pop(); // discard the connected edge

        // The timeout boundary with no follow-up packet fires gone on its own.
        ingress.step(t0 + timeout, None);
        assert_eq!(
            connection_from_u8(state.connection.load(Ordering::Relaxed)),
            Connection::Gone,
            "the timeout stores the gone atomic"
        );
        let seen: Vec<PeerEvent> = std::iter::from_fn(|| events.try_pop()).collect();
        assert_eq!(
            seen,
            vec![PeerEvent::Gone],
            "a drained gone event implies the atomic already reads gone"
        );
    }

    #[test]
    fn ever_gone_sticks_across_a_reconnect() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        let mut sender = AudioSender::new();
        let first = sender.packet(100, 0, &[0.1; 480]);
        ingress.step(t0, Some(&first));
        assert!(
            !state.ever_gone.load(Ordering::Relaxed),
            "a live peer has never gone"
        );

        ingress.step(t0 + timeout, None);
        assert!(
            state.ever_gone.load(Ordering::Relaxed),
            "the timeout sets the sticky flag"
        );

        let resumed = sender.packet(100, 1, &[0.2; 480]);
        ingress.step(t0 + timeout * 2, Some(&resumed));
        drain_playout(&mut playout);
        assert_eq!(
            connection_from_u8(state.connection.load(Ordering::Relaxed)),
            Connection::Connected,
            "the peer reconnects on the next accepted packet"
        );
        assert!(
            state.ever_gone.load(Ordering::Relaxed),
            "a reconnect never clears the sticky flag"
        );
    }

    #[test]
    fn restart_discards_queued_audio_through_the_live_callback() {
        let LiveCore {
            mut renderer,
            playout,
            reset,
            ..
        } = live_core(48_000, 1, 1 << 15, 1 << 16, 1 << 16);
        let (mut ingress, _events, _counters, _state) = make_ingress(48_000, playout, reset);
        let t0 = Instant::now();
        let step_a = std::f32::consts::TAU * 440.0 / 48_000.0;
        let step_b = std::f32::consts::TAU * 1_000.0 / 48_000.0;
        let stream_a = tone(480 * 7, step_a, 0.5);
        let mut sender_a = AudioSender::new();
        for (seq, frame) in stream_a.chunks_exact(480).enumerate() {
            let packet = sender_a.packet(100, seq as u64, frame);
            ingress.step(t0, Some(&packet));
        }
        let mut pre = vec![9.0f32; 2000];
        renderer.render(&mut pre);
        assert!(goertzel(&pre, 48_000, 440.0) > 1.0);

        let stream_b = tone(480 * 7, step_b, 0.5);
        let mut sender_b = AudioSender::new();
        for (seq, frame) in stream_b.chunks_exact(480).enumerate() {
            let packet = sender_b.packet(200, seq as u64, frame);
            ingress.step(t0, Some(&packet));
        }
        let mut after_reset = vec![9.0f32; 500];
        renderer.render(&mut after_reset);
        assert!(
            after_reset.iter().all(|&sample| sample == 0.0),
            "the bump discards queued A and B pushed before the callback observes it"
        );

        for (index, frame) in stream_b.chunks_exact(480).enumerate() {
            let packet = sender_b.packet(200, 7 + index as u64, frame);
            ingress.step(t0, Some(&packet));
        }
        let mut refilled = vec![9.0f32; 2000];
        renderer.render(&mut refilled);
        let old_tone = goertzel(&refilled, 48_000, 440.0);
        let fresh_tone = goertzel(&refilled, 48_000, 1_000.0);
        assert!(
            fresh_tone > 10.0 * old_tone && fresh_tone > 1.0,
            "fresh={fresh_tone}, old={old_tone}"
        );
    }

    fn bind_loopback() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    fn loopback_dest(handle: &NetworkHandle) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, handle.local_addr().port()))
    }

    fn start_handle(peer: SocketAddr, capture_rate: u32) -> NetworkHandle {
        start_handle_seat(peer, capture_rate, None)
    }

    fn free_port() -> u16 {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn two_default_handles_resolve_opposite_seats_within_one_exchange() {
        // The zero-config path end to end: two real threads pointed at each other, no
        // explicit claims, must converge on seats 0 and 1 with each side seeing the other's.
        let mut pair = None;
        for _ in 0..3 {
            let (port_a, port_b) = (free_port(), free_port());
            let core_a = live_core(48_000, 1, 1 << 14, 1 << 14, 1 << 14);
            let core_b = live_core(48_000, 1, 1 << 14, 1 << 14, 1 << 14);
            let start_pair = |port: u16, peer_port: u16, core: LiveCore| {
                start(
                    port,
                    SocketAddr::from((Ipv4Addr::LOCALHOST, peer_port)),
                    48_000,
                    48_000,
                    None,
                    Brirs::prepare(48_000).unwrap(),
                    core.playout,
                    core.reset,
                    core.underruns,
                )
            };
            // The free ports were released before the bind; retry the rare steal, shutting
            // down any half-started side so no thread outlives the attempt.
            match (
                start_pair(port_a, port_b, core_a),
                start_pair(port_b, port_a, core_b),
            ) {
                (Ok(a), Ok(b)) => {
                    pair = Some((a, b));
                    break;
                }
                (Ok(a), Err(_)) => a.shutdown(),
                (Err(_), Ok(b)) => b.shutdown(),
                (Err(_), Err(_)) => {}
            }
        }
        let (a, b) = pair.expect("three attempts hit a socket bind failure");

        let deadline = Instant::now() + Duration::from_secs(5);
        let converged = loop {
            let seats = (a.own_seat(), a.peer_seat(), b.own_seat(), b.peer_seat());
            if let (Some(a_own), Some(a_peer), Some(b_own), Some(b_peer)) = seats {
                break (a_own, a_peer, b_own, b_peer);
            }
            assert!(
                Instant::now() < deadline,
                "the two-default handshake never converged: {seats:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        let (a_own, a_peer, b_own, b_peer) = converged;
        assert_eq!(a_peer, b_own, "A sees B's seat");
        assert_eq!(b_peer, a_own, "B sees A's seat");
        let mut pair = [a_own, b_own];
        pair.sort_unstable();
        assert_eq!(pair, [0, 1], "the default pair takes seats 0 and 1");
        assert_eq!(a.seat_conflict(), None);
        assert_eq!(b.seat_conflict(), None);

        a.shutdown();
        b.shutdown();
    }

    fn start_handle_seat(peer: SocketAddr, capture_rate: u32, seat: Option<u8>) -> NetworkHandle {
        let core = live_core(
            48_000,
            1,
            samples_at_rate(PLAYOUT_RING_MS, 48_000),
            1 << 16,
            1 << 16,
        );
        start(
            0,
            peer,
            capture_rate,
            48_000,
            seat,
            Brirs::prepare(48_000).unwrap(),
            core.playout,
            core.reset,
            core.underruns,
        )
        .unwrap()
    }

    fn is_audio(datagram: &[u8]) -> bool {
        matches!(decode(datagram), Some(Packet::Audio { .. }))
    }

    fn is_ping(datagram: &[u8]) -> bool {
        matches!(decode(datagram), Some(Packet::Ping { .. }))
    }

    fn ping_is_muted(datagram: &[u8]) -> bool {
        matches!(decode(datagram), Some(Packet::Ping { muted: true, .. }))
    }

    fn goertzel(samples: &[f32], rate: u32, freq: f32) -> f32 {
        let w = 2.0 * std::f32::consts::PI * freq / rate as f32;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &sample in samples {
            let s0 = sample + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2).sqrt()
    }

    fn collect_for(sock: &UdpSocket, window: Duration) -> Vec<Vec<u8>> {
        sock.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let mut packets = Vec::new();
        let start = Instant::now();
        let mut buf = [0u8; RECV_BUF_LEN];
        while start.elapsed() < window {
            match sock.recv_from(&mut buf) {
                Ok((len, _)) => packets.push(buf[..len].to_vec()),
                Err(ref err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
        packets
    }

    fn wait_for_flagged_ping(sock: &UdpSocket, muted: bool, deadline: Duration) -> bool {
        sock.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let start = Instant::now();
        let mut buf = [0u8; RECV_BUF_LEN];
        while start.elapsed() < deadline {
            if let Ok((len, _)) = sock.recv_from(&mut buf)
                && let Some(Packet::Ping { muted: flag, .. }) = decode(&buf[..len])
                && flag == muted
            {
                return true;
            }
        }
        false
    }

    #[test]
    fn pushed_samples_become_well_formed_audio_packets() {
        for capture_rate in [44_100u32, 48_000] {
            let peer = bind_loopback();
            let mut handle = start_handle(peer.local_addr().unwrap(), capture_rate);
            let capture_frame_len = samples_at_rate(AUDIO_FRAME_MS, capture_rate);

            handle.push_samples(&vec![0.25f32; capture_frame_len * 6]);
            let packets = collect_for(&peer, Duration::from_millis(500));

            let mut audio_seqs = Vec::new();
            let mut ping_seqs = Vec::new();
            let mut epoch_seen = None;
            let mut decoder = Decoder::new().unwrap();
            for raw in &packets {
                assert_eq!(raw[0], 3, "version byte");
                match decode(raw).unwrap() {
                    Packet::Audio {
                        epoch,
                        sequence,
                        payload,
                    } => {
                        assert_eq!(raw[1], 1, "audio type byte");
                        assert_eq!(decoder.decode(&payload).unwrap().len(), 480);
                        if let Some(seen) = epoch_seen {
                            assert_eq!(epoch, seen, "one epoch per session");
                        }
                        epoch_seen = Some(epoch);
                        audio_seqs.push(sequence);
                    }
                    Packet::Ping { sequence, .. } => {
                        assert_eq!(raw[1], 2, "ping type byte");
                        ping_seqs.push(sequence);
                    }
                }
            }

            assert!(
                !audio_seqs.is_empty(),
                "audio packets arrive at {capture_rate}"
            );
            assert_eq!(audio_seqs[0], 0, "audio sequence starts at 0");
            assert!(
                audio_seqs.windows(2).all(|pair| pair[1] > pair[0]),
                "audio sequence is monotonic"
            );
            assert!(epoch_seen.unwrap() > 0, "epoch is ms since the Unix epoch");
            assert!(!ping_seqs.is_empty(), "pings arrive");
            assert_eq!(ping_seqs[0], 0, "ping sequence starts at 0");
            assert!(
                ping_seqs.windows(2).all(|pair| pair[1] > pair[0]),
                "ping sequence is independently monotonic"
            );

            handle.shutdown();
        }
    }

    #[test]
    fn non_48_khz_capture_is_resampled_to_canonical_wire_frames() {
        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 44_100);
        let input = (0..13_230)
            .map(|n| (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / 44_100.0).sin() * 0.25)
            .collect::<Vec<_>>();

        handle.push_samples(&input);
        let packets = collect_for(&peer, Duration::from_millis(500));
        let mut decoder = Decoder::new().unwrap();
        let audio = packets
            .iter()
            .filter_map(|raw| match decode(raw) {
                Some(Packet::Audio { payload, .. }) => {
                    Some(decoder.decode(&payload).unwrap().to_vec())
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(!audio.is_empty(), "resampled audio packets arrive");
        assert!(
            audio.iter().all(|samples| samples.len() == 480),
            "every packet decodes to one canonical wire frame"
        );
        let samples = audio.into_iter().flatten().collect::<Vec<_>>();
        let tone = goertzel(&samples, 48_000, 1000.0);
        for other in [500.0, 2000.0, 4000.0] {
            assert!(
                tone > 4.0 * goertzel(&samples, 48_000, other),
                "1 kHz should dominate over {other} Hz"
            );
        }

        handle.shutdown();
    }

    #[test]
    fn mute_stops_audio_while_pings_carry_the_flag() {
        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 48_000);
        let frame_len = samples_at_rate(AUDIO_FRAME_MS, 48_000);

        handle.push_samples(&vec![0.2f32; frame_len * 4]);
        let before = collect_for(&peer, Duration::from_millis(150));
        assert!(
            before.iter().any(|p| is_audio(p)),
            "audio flows while unmuted"
        );

        handle.set_muted(true);
        assert!(
            wait_for_flagged_ping(&peer, true, Duration::from_millis(150)),
            "a flagged ping arrives well under one cadence"
        );

        handle.push_samples(&vec![0.2f32; frame_len * 4]);
        let muted_window = collect_for(&peer, Duration::from_millis(300));
        assert!(
            !muted_window.iter().any(|p| is_audio(p)),
            "no audio datagrams while muted"
        );
        assert!(
            muted_window
                .iter()
                .filter(|p| is_ping(p))
                .all(|p| ping_is_muted(p)),
            "pings keep arriving with the flag set"
        );

        handle.set_muted(false);
        assert!(
            wait_for_flagged_ping(&peer, false, Duration::from_millis(150)),
            "a prompt unmuted ping follows the toggle"
        );

        handle.push_samples(&vec![0.2f32; frame_len * 4]);
        let after = collect_for(&peer, Duration::from_millis(300));
        assert!(after.iter().any(|p| is_audio(p)), "audio resumes on unmute");

        handle.shutdown();
    }

    #[test]
    fn stop_sending_flushes_one_zero_padded_sub_frame() {
        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 48_000);
        let samples = vec![0.25f32; 137];

        handle.push_samples(&samples);
        handle.stop_sending();

        let settle = READ_TIMEOUT.as_millis() as u64 + PING_INTERVAL_MS;
        let packets = collect_for(&peer, Duration::from_millis(settle));
        let audio = packets
            .iter()
            .filter_map(|raw| match decode(raw) {
                Some(Packet::Audio { payload, .. }) => Some(payload),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(audio.len(), 1, "one final audio packet");
        let mut expected_frame = samples.clone();
        expected_frame.resize(480, 0.0);
        let expected_payload = Encoder::new()
            .unwrap()
            .encode(&expected_frame)
            .unwrap()
            .to_vec();
        assert_eq!(
            audio[0], expected_payload,
            "the remainder is zero-padded before encoding"
        );

        handle.push_samples(&vec![0.5; 480]);
        let after = collect_for(&peer, Duration::from_millis(PING_INTERVAL_MS * 2));
        assert!(after.is_empty(), "no audio or ping after the final frame");

        handle.shutdown();
    }

    #[test]
    fn stop_sending_flushes_one_resampled_zero_padded_sub_frame() {
        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 44_100);
        let samples = vec![0.25f32; 137];

        handle.push_samples(&samples);
        handle.stop_sending();

        let settle = READ_TIMEOUT.as_millis() as u64 + PING_INTERVAL_MS;
        let packets = collect_for(&peer, Duration::from_millis(settle));
        let audio = packets
            .iter()
            .filter_map(|raw| match decode(raw) {
                Some(Packet::Audio { payload, .. }) => Some(payload),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(audio.len(), 1, "one final audio packet");
        let mut expected_frame = Vec::new();
        let mut reference_resampler = StreamResampler::new(44_100, 48_000).unwrap();
        reference_resampler.push(&samples, &mut expected_frame);
        reference_resampler.flush(&mut expected_frame);
        expected_frame.resize(480, 0.0);
        let expected_payload = Encoder::new()
            .unwrap()
            .encode(&expected_frame)
            .unwrap()
            .to_vec();
        assert_eq!(
            audio[0], expected_payload,
            "the resampled remainder is zero-padded before encoding"
        );

        handle.shutdown();
    }

    #[test]
    fn stop_sending_while_muted_discards_the_flush_frame() {
        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 48_000);

        handle.push_samples(&vec![0.25; 137]);
        handle.set_muted(true);
        handle.stop_sending();

        let settle = READ_TIMEOUT.as_millis() as u64 + PING_INTERVAL_MS;
        let packets = collect_for(&peer, Duration::from_millis(settle));
        assert!(
            !packets.iter().any(|packet| is_audio(packet)),
            "muted EOF sends no flush frame"
        );

        handle.push_samples(&vec![0.5; 480]);
        let after = collect_for(&peer, Duration::from_millis(PING_INTERVAL_MS * 2));
        assert!(after.is_empty(), "no audio or ping after muted EOF");

        handle.shutdown();
    }

    #[test]
    fn stop_sending_silences_audio_and_pings() {
        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 48_000);
        let frame_len = samples_at_rate(AUDIO_FRAME_MS, 48_000);

        handle.push_samples(&vec![0.2f32; frame_len * 4 + 137]);
        let before = collect_for(&peer, Duration::from_millis(150));
        assert!(
            before.iter().any(|p| is_audio(p)),
            "audio flows before the stop"
        );

        assert!(!handle.muted());
        handle.stop_sending();

        let settle = READ_TIMEOUT.as_millis() as u64 + PING_INTERVAL_MS;
        let final_packets = collect_for(&peer, Duration::from_millis(settle));
        assert_eq!(
            final_packets
                .iter()
                .filter(|packet| is_audio(packet))
                .count(),
            1,
            "one pending remainder flushes at the stop edge"
        );
        assert!(
            final_packets.iter().all(|packet| is_audio(packet)),
            "no ping follows the stop edge"
        );

        handle.push_samples(&vec![0.2f32; frame_len * 4]);
        let after = collect_for(&peer, Duration::from_millis(PING_INTERVAL_MS * 3));
        assert!(
            after.is_empty(),
            "no datagram of either type after the flush, even with fresh samples"
        );

        handle.shutdown();
    }

    #[test]
    fn stop_sending_keeps_the_receive_side_live() {
        let peer = bind_loopback();
        let handle = start_handle(peer.local_addr().unwrap(), 48_000);

        handle.stop_sending();
        let settle = READ_TIMEOUT.as_millis() as u64 + PING_INTERVAL_MS;
        let _ = collect_for(&peer, Duration::from_millis(settle));

        peer.send_to(&encode_ping(1, 0, true, None), loopback_dest(&handle))
            .unwrap();

        let deadline = Instant::now();
        while deadline.elapsed() < Duration::from_secs(2) {
            if handle.connection() == Connection::Connected && handle.peer_muted() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            handle.connection(),
            Connection::Connected,
            "an inbound ping still connects after stop-sending"
        );
        assert!(
            handle.peer_muted(),
            "an inbound ping still updates mute state after stop-sending"
        );

        handle.shutdown();
    }

    #[test]
    fn datagram_from_a_stranger_changes_nothing() {
        let peer = bind_loopback();
        let stranger = bind_loopback();
        let (playout_prod, playout) = HeapRb::<[f32; 5]>::new(1 << 15).split();
        let handle = start(
            0,
            peer.local_addr().unwrap(),
            48_000,
            48_000,
            None,
            Brirs::prepare(48_000).unwrap(),
            playout_prod,
            reset_control(),
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();

        assert!(
            wait_for_flagged_ping(&peer, false, Duration::from_secs(2)),
            "the thread is running once its startup ping arrives"
        );
        let valid = AudioSender::new().packet(1, 0, &[0.5; 480]);
        stranger.send_to(&valid, loopback_dest(&handle)).unwrap();

        let settle = Instant::now();
        while settle.elapsed() < Duration::from_millis(300) {
            assert_eq!(handle.connection(), Connection::Waiting);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(handle.connection(), Connection::Waiting);
        assert_eq!(handle.malformed(), 0);
        assert_eq!(handle.stale(), 0);
        assert_eq!(handle.playout_overflows(), 0);
        assert_eq!(playout.occupied_len(), 0, "playout stays empty");

        handle.shutdown();
    }

    #[test]
    fn shutdown_joins_and_releases_the_port() {
        let peer = bind_loopback();
        let handle = start_handle(peer.local_addr().unwrap(), 48_000);
        let local = handle.local_addr();
        handle.shutdown();

        assert!(
            UdpSocket::bind(local).is_ok(),
            "the bound port is free once shutdown joins the thread"
        );
    }

    #[test]
    fn the_startup_ping_precedes_any_audio_on_the_wire() {
        let peer = bind_loopback();
        let peer_addr = peer.local_addr().unwrap();
        let socket = bind_loopback();
        socket.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        let frame_len = samples_at_rate(AUDIO_FRAME_MS, 48_000);

        // The outbound ring holds a full frame BEFORE the loop runs, yet the ping goes out first.
        let (mut outbound_prod, outbound_cons) = HeapRb::<f32>::new(MIN_RING_CAPACITY).split();
        assert_eq!(
            outbound_prod.push_slice(&vec![0.3f32; frame_len]),
            frame_len
        );
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1 << 14).split();
        let (ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            socket.local_addr().unwrap().port(),
            peer_addr.port(),
            None,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || {
                run(
                    socket,
                    peer_addr,
                    100,
                    48_000,
                    outbound_cons,
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(AtomicBool::new(false)),
                    stop,
                    ingress,
                )
            }
        });

        let packets = collect_for(&peer, Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();

        assert!(!packets.is_empty(), "datagrams arrive");
        assert!(
            is_ping(&packets[0]),
            "the first datagram on the wire is the ping, not audio"
        );
        assert!(
            packets.iter().any(|p| is_audio(p)),
            "the queued frame still goes out after the ping"
        );

        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 48_000);
        handle.push_samples(&vec![0.3f32; 137]);
        handle.stop_sending();

        let packets = collect_for(&peer, Duration::from_millis(300));
        assert!(
            packets.first().is_some_and(|packet| is_ping(packet)),
            "the startup ping precedes immediate EOF flush audio"
        );
        assert!(
            packets.iter().skip(1).any(|packet| is_audio(packet)),
            "the immediate EOF flush audio follows the startup ping"
        );
        handle.shutdown();
    }

    #[test]
    fn an_explicit_seat_rides_the_startup_ping() {
        let peer = bind_loopback();
        let handle = start_handle_seat(peer.local_addr().unwrap(), 48_000, Some(3));
        let packets = collect_for(&peer, Duration::from_millis(300));
        let first_ping = packets.iter().find_map(|p| match decode(p) {
            Some(Packet::Ping { seat, .. }) => Some(seat),
            _ => None,
        });
        assert_eq!(
            first_ping,
            Some(Some(3)),
            "the explicit claim rides the first ping"
        );
        handle.shutdown();
    }

    #[test]
    fn default_seat_resolves_from_the_ordering_key() {
        // A lower peer key makes the local key the higher one, so the local seat is 1.
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            None,
        );
        ingress.step(Instant::now(), Some(&encode_ping(50, 0, false, None)));
        assert_eq!(
            ingress.own_seat(),
            Some(1),
            "the higher local key takes seat 1"
        );

        // A higher peer key makes the local key the lower one, so the local seat is 0.
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            None,
        );
        ingress.step(Instant::now(), Some(&encode_ping(200, 0, false, None)));
        assert_eq!(
            ingress.own_seat(),
            Some(0),
            "the lower local key takes seat 0"
        );
    }

    #[test]
    fn audio_never_resolves_the_default_seat() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1 << 14).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            None,
        );
        let t0 = Instant::now();

        let audio = AudioSender::new().packet(200, 0, &[0.1; 480]);
        ingress.step(t0, Some(&audio));
        assert_eq!(
            ingress.own_seat(),
            None,
            "audio alone never resolves a default seat"
        );
        ingress.step(t0, Some(&encode_ping(200, 0, false, None)));
        assert_eq!(
            ingress.own_seat(),
            Some(0),
            "the first accepted ping resolves it"
        );
    }

    #[test]
    fn the_default_avoids_a_peer_claim_on_the_candidate() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            None,
        );
        // The higher peer key derives candidate 0; the peer already claims 0, so we take 1.
        ingress.step(Instant::now(), Some(&encode_ping(200, 0, false, Some(0))));
        assert_eq!(
            ingress.own_seat(),
            Some(1),
            "an equal claim pushes us to the other seat"
        );
    }

    #[test]
    fn a_non_candidate_peer_claim_leaves_the_derived_seat() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            None,
        );
        // The higher peer key derives candidate 0; a claim on seat 4 is no obstacle.
        ingress.step(Instant::now(), Some(&encode_ping(200, 0, false, Some(4))));
        assert_eq!(
            ingress.own_seat(),
            Some(0),
            "an unrelated claim never moves the default off its candidate"
        );
    }

    #[test]
    fn an_exact_key_tie_takes_seat_one() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            None,
        );
        // Same epoch ms and same port: the local key is not lower, so seat 1.
        ingress.step(Instant::now(), Some(&encode_ping(100, 0, false, None)));
        assert_eq!(
            ingress.own_seat(),
            Some(1),
            "an exact ordering-key tie derives seat 1"
        );
    }

    #[test]
    fn a_resolved_seat_survives_a_later_peer_epoch_change() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            1_000,
            5_000,
            5_000,
            None,
        );
        let t0 = Instant::now();

        // A lower peer key resolves seat 1.
        ingress.step(t0, Some(&encode_ping(200, 0, false, None)));
        assert_eq!(ingress.own_seat(), Some(1));

        // A higher-epoch peer session would derive seat 0, but the resolved seat sticks.
        ingress.step(t0, Some(&encode_ping(2_000, 0, false, None)));
        assert_eq!(
            ingress.own_seat(),
            Some(1),
            "a later peer epoch never moves the resolved seat"
        );
    }

    #[test]
    fn the_peer_seat_binds_to_the_epoch_value() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(1 << 14).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            1_000,
            5_000,
            5_000,
            None,
        );
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        // The first non-255 claim binds.
        ingress.step(t0, Some(&encode_ping(100, 0, false, Some(2))));
        assert_eq!(ingress.peer_seat, Some(2), "the first claim binds");

        // A differing same-epoch claim is ignored.
        ingress.step(t0, Some(&encode_ping(100, 1, false, Some(4))));
        assert_eq!(
            ingress.peer_seat,
            Some(2),
            "a later same-epoch claim never rebinds"
        );

        // Gone, then an equal-epoch recovery retains the binding.
        ingress.step(t0 + timeout, None);
        ingress.step(t0 + timeout * 2, Some(&encode_ping(100, 2, false, None)));
        assert_eq!(
            ingress.peer_seat,
            Some(2),
            "an equal-epoch gone/recovery keeps the binding"
        );

        // A different adopted epoch clears the binding until its first claiming ping.
        let audio = AudioSender::new().packet(200, 0, &[0.1; 480]);
        ingress.step(t0 + timeout * 2, Some(&audio));
        assert_eq!(
            ingress.peer_seat, None,
            "a different adopted epoch clears the binding"
        );
        ingress.step(t0 + timeout * 2, Some(&encode_ping(200, 0, false, Some(1))));
        assert_eq!(
            ingress.peer_seat,
            Some(1),
            "the new epoch's first claiming ping rebinds"
        );
    }

    fn wait_for_ping_where(
        sock: &UdpSocket,
        deadline: Duration,
        pred: impl Fn(Option<u8>) -> bool,
    ) -> bool {
        sock.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let start = Instant::now();
        let mut buf = [0u8; RECV_BUF_LEN];
        while start.elapsed() < deadline {
            if let Ok((len, _)) = sock.recv_from(&mut buf)
                && let Some(Packet::Ping { seat, .. }) = decode(&buf[..len])
                && pred(seat)
            {
                return true;
            }
        }
        false
    }

    #[test]
    fn a_resolved_seat_is_announced_promptly() {
        let peer = bind_loopback();
        let handle = start_handle(peer.local_addr().unwrap(), 48_000);

        // The startup ping is unclaimed, so the cadence clock is already running when the
        // resolving claim lands; only the prompt-send path beats the 150 ms deadline.
        assert!(
            wait_for_ping_where(&peer, Duration::from_secs(2), |seat| seat.is_none()),
            "the startup ping goes out unclaimed"
        );
        peer.send_to(
            &encode_ping(1_000, 0, false, Some(4)),
            loopback_dest(&handle),
        )
        .unwrap();
        assert!(
            wait_for_ping_where(&peer, Duration::from_millis(150), |seat| seat.is_some()),
            "the resolved seat is announced well under one ping cadence"
        );
        handle.shutdown();
    }

    fn poll_peer_seat(handle: &NetworkHandle, want: Option<u8>, cap: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < cap {
            if handle.peer_seat() == want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.peer_seat() == want
    }

    #[test]
    fn the_peer_seat_atomic_tracks_bind_and_clear() {
        let peer = bind_loopback();
        let handle = start_handle(peer.local_addr().unwrap(), 48_000);
        let dest = loopback_dest(&handle);
        assert_eq!(handle.peer_seat(), None, "unknown before any claim");

        peer.send_to(&encode_ping(1_000, 0, false, Some(2)), dest)
            .unwrap();
        assert!(
            poll_peer_seat(&handle, Some(2), Duration::from_secs(2)),
            "the first claim binds the peer seat"
        );

        // A different adopted epoch (audio carries it) clears the binding.
        let audio = AudioSender::new().packet(2_000, 0, &[0.1; 480]);
        peer.send_to(&audio, dest).unwrap();
        assert!(
            poll_peer_seat(&handle, None, Duration::from_secs(2)),
            "a different epoch clears the peer seat"
        );

        // The new epoch's first claiming ping rebinds.
        peer.send_to(&encode_ping(2_000, 0, false, Some(5)), dest)
            .unwrap();
        assert!(
            poll_peer_seat(&handle, Some(5), Duration::from_secs(2)),
            "the new epoch's claim rebinds the peer seat"
        );
        handle.shutdown();
    }

    fn tone(len: usize, step: f32, amp: f32) -> Vec<f32> {
        (0..len).map(|i| (i as f32 * step).sin() * amp).collect()
    }

    #[test]
    fn the_spatial_lane_matches_the_seat_ir_once_engaged() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            Some(0),
        );
        let t0 = Instant::now();

        // The peer claim engages the seat filter before any audio arrives.
        ingress.step(t0, Some(&encode_ping(100, 0, false, Some(2))));
        let raw = tone(960, 0.05, 0.5);
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let decoded =
            send_audio_frames(&mut sender, &mut reference, &mut ingress, t0, 100, 0, &raw);

        let (dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);
        assert_eq!(dry.len(), decoded.len());

        let direction = relative_azimuth(0, 2);
        assert_eq!(direction, Direction::Left60, "seat 0 hears seat 2 at L60°");
        let (ref_l, ref_r) = seat_reference(direction, &[&decoded[..448], &decoded[448..]]);
        let n = crossfade_frames(48_000);
        for i in n..decoded.len() {
            assert_eq!(sl[i], ref_l[i], "spatial left matches the seat IR at {i}");
            assert_eq!(sr[i], ref_r[i], "spatial right matches the seat IR at {i}");
        }
        assert_ne!(sl, dry, "the engaged spatial lane is not the dry copy");
    }

    #[test]
    fn the_engage_fade_blends_deterministically_over_the_crossfade_window() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            Some(0),
        );
        let t0 = Instant::now();

        ingress.step(t0, Some(&encode_ping(100, 0, false, Some(2))));
        let raw = tone(960, 0.05, 0.5);
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let decoded =
            send_audio_frames(&mut sender, &mut reference, &mut ingress, t0, 100, 0, &raw);

        let (dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);
        let (ref_l, ref_r) =
            seat_reference(relative_azimuth(0, 2), &[&decoded[..448], &decoded[448..]]);
        let n = crossfade_frames(48_000);
        assert!(decoded.len() > n, "the stream outlasts the fade window");
        for i in 0..n {
            let w = (i + 1) as f32 / n as f32;
            assert_eq!(
                sl[i],
                dry[i] * (1.0 - w) + ref_l[i] * w,
                "spatial left fade sample {i}"
            );
            assert_eq!(
                sr[i],
                dry[i] * (1.0 - w) + ref_r[i] * w,
                "spatial right fade sample {i}"
            );
        }
        assert_eq!(
            sl[n - 1],
            ref_l[n - 1],
            "the last fade frame is pure spatial"
        );
        assert_eq!(
            sl[n], ref_l[n],
            "the frame after the fade stays pure spatial"
        );
    }

    #[test]
    fn a_differing_same_epoch_claim_leaves_the_engaged_filter_untouched() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            Some(0),
        );
        let t0 = Instant::now();

        // Engage seat 2's filter.
        ingress.step(t0, Some(&encode_ping(100, 0, false, Some(2))));
        let first = tone(480, 0.05, 0.5);
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let mut decoded = send_audio_frames(
            &mut sender,
            &mut reference,
            &mut ingress,
            t0,
            100,
            0,
            &first,
        );

        // A differing same-epoch claim is ignored and never rebuilds the filter.
        ingress.step(t0, Some(&encode_ping(100, 1, false, Some(3))));
        let second = tone(480, 0.08, 0.5);
        decoded.extend_from_slice(&send_audio_frames(
            &mut sender,
            &mut reference,
            &mut ingress,
            t0,
            100,
            1,
            &second,
        ));

        let (_dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);
        let chunks = [&decoded[..448], &decoded[448..]];
        let (ref2_l, ref2_r) = seat_reference(relative_azimuth(0, 2), &chunks);
        let (ref3_l, _ref3_r) = seat_reference(relative_azimuth(0, 3), &chunks);
        assert_ne!(ref2_l, ref3_l, "the two seats' references genuinely differ");

        let total = decoded.len();
        let n = crossfade_frames(48_000);
        for i in n..total {
            assert_eq!(sl[i], ref2_l[i], "spatial left stays on seat 2 at {i}");
            assert_eq!(sr[i], ref2_r[i], "spatial right stays on seat 2 at {i}");
        }
    }

    #[test]
    fn a_gone_then_equal_epoch_recovery_rebuilds_the_same_seat_filter() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            Some(0),
        );
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        // Engage seat 2 and prime the convolver, then discard that output.
        ingress.step(t0, Some(&encode_ping(100, 0, false, Some(2))));
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        send_audio_frames(
            &mut sender,
            &mut reference,
            &mut ingress,
            t0,
            100,
            0,
            &tone(480, 0.07, 0.4),
        );
        drain_lanes(&mut playout);

        // Gone, then an equal-epoch recovery ping fires the adoption reset.
        ingress.step(t0 + timeout, None);
        ingress.step(t0 + timeout * 2, Some(&encode_ping(100, 1, false, None)));
        assert_eq!(
            ingress.peer_seat,
            Some(2),
            "the equal-epoch binding survives"
        );

        // Fresh audio after recovery: decoder and filter restart and fade in again.
        reference.reset().unwrap();
        let post = tone(960, 0.03, 0.3);
        let decoded = send_audio_frames(
            &mut sender,
            &mut reference,
            &mut ingress,
            t0 + timeout * 2,
            100,
            0,
            &post,
        );

        let (_dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);
        assert_eq!(sl.len(), decoded.len(), "only post-recovery audio remains");

        let (ref_l, ref_r) =
            seat_reference(relative_azimuth(0, 2), &[&decoded[..448], &decoded[448..]]);
        let n = crossfade_frames(48_000);
        for i in n..decoded.len() {
            assert_eq!(sl[i], ref_l[i], "the rebuilt seat-2 filter matches at {i}");
            assert_eq!(sr[i], ref_r[i]);
        }
    }

    #[test]
    fn a_different_adopted_epoch_falls_back_to_dry_then_engages_the_new_seat() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            100,
            5_000,
            5_000,
            Some(0),
        );
        let t0 = Instant::now();

        // Engage seat 2 at epoch 100.
        ingress.step(t0, Some(&encode_ping(100, 0, false, Some(2))));
        let mut old_sender = AudioSender::new();
        let mut old_reference = Decoder::new().unwrap();
        send_audio_frames(
            &mut old_sender,
            &mut old_reference,
            &mut ingress,
            t0,
            100,
            0,
            &tone(480, 0.05, 0.5),
        );
        drain_lanes(&mut playout);

        // A higher adopted epoch clears the binding: the spatial lane falls back to the dry copy.
        let mut sender = AudioSender::new();
        let mut reference = Decoder::new().unwrap();
        let bridge = tone(960, 0.09, 0.4);
        send_audio_frames(
            &mut sender,
            &mut reference,
            &mut ingress,
            t0,
            200,
            0,
            &bridge,
        );
        let (dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);
        assert_eq!(sl, dry, "spatial left is the dry copy while unbound");
        assert_eq!(sr, dry, "spatial right is the dry copy while unbound");

        // The new epoch's claiming ping engages the new seat's filter.
        ingress.step(t0, Some(&encode_ping(200, 0, false, Some(3))));
        let late = tone(960, 0.03, 0.3);
        let decoded =
            send_audio_frames(&mut sender, &mut reference, &mut ingress, t0, 200, 2, &late);
        let (_dry, _cl, _cr, sl, sr) = drain_lanes(&mut playout);

        let direction = relative_azimuth(0, 3);
        assert_eq!(direction, Direction::Right30, "seat 0 hears seat 3 at R30°");
        let (ref_l, ref_r) = seat_reference(direction, &[&decoded[..448], &decoded[448..]]);
        let n = crossfade_frames(48_000);
        for i in n..decoded.len() {
            assert_eq!(sl[i], ref_l[i], "the new seat-3 filter matches at {i}");
            assert_eq!(sr[i], ref_r[i]);
        }
    }

    fn conflict_ingress(
        own_epoch: u64,
        own_seat: u8,
    ) -> (Ingress, HeapCons<[f32; 5]>, Arc<PublishedState>) {
        let (playout_prod, playout) = HeapRb::<[f32; 5]>::new(1 << 14).split();
        let (ingress, _events, _counters, state) = make_seated_ingress(
            48_000,
            playout_prod,
            reset_control(),
            own_epoch,
            5_000,
            5_000,
            Some(own_seat),
        );
        (ingress, playout, state)
    }

    fn verdict(state: &PublishedState) -> Option<u8> {
        seat_from_u8(state.conflict_seat.load(Ordering::Relaxed))
    }

    fn marker(state: &PublishedState) -> bool {
        state.peer_conflict.load(Ordering::Relaxed)
    }

    #[test]
    fn a_conflicting_claim_with_a_lower_peer_key_stores_the_loser_verdict() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 3);
        // Peer claims seat 3 with an older (lower) epoch: the local key is the higher one.
        ingress.step(Instant::now(), Some(&encode_ping(50, 0, false, Some(3))));
        assert_eq!(
            verdict(&state),
            Some(3),
            "the higher-key loser stores the terminal verdict with the conflicting seat"
        );
        assert!(!marker(&state), "the loser never sets the winner marker");
    }

    #[test]
    fn a_conflicting_claim_with_a_higher_peer_key_sets_the_winner_marker() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 3);
        // Peer claims seat 3 with a newer (higher) epoch: the local key is the lower one.
        ingress.step(Instant::now(), Some(&encode_ping(2_000, 0, false, Some(3))));
        assert!(marker(&state), "the lower-key winner marks the peer row");
        assert_eq!(
            verdict(&state),
            None,
            "the winner never stores a terminal verdict"
        );
    }

    #[test]
    fn an_exact_key_tie_stores_the_loser_verdict() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 2);
        // Same epoch ms and same port: the keys are exactly equal, so both sides exit.
        ingress.step(Instant::now(), Some(&encode_ping(1_000, 0, false, Some(2))));
        assert_eq!(
            verdict(&state),
            Some(2),
            "an exact key tie stores the verdict on both sides"
        );
        assert!(!marker(&state));
    }

    #[test]
    fn an_ignored_same_epoch_claim_equal_to_the_local_seat_creates_no_conflict() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 3);
        let t0 = Instant::now();

        // A first non-conflicting binding leaves both conflict slots clear.
        ingress.step(t0, Some(&encode_ping(50, 0, false, Some(1))));
        assert_eq!(ingress.peer_seat, Some(1));
        assert_eq!(verdict(&state), None);
        assert!(!marker(&state));

        // A later same-epoch claim equal to the local seat is ignored: it can neither create nor
        // clear a conflict.
        ingress.step(t0, Some(&encode_ping(50, 1, false, Some(3))));
        assert_eq!(
            ingress.peer_seat,
            Some(1),
            "the same-epoch claim never rebinds"
        );
        assert_eq!(
            verdict(&state),
            None,
            "an ignored same-epoch claim never creates a verdict"
        );
        assert!(!marker(&state));
    }

    #[test]
    fn the_winner_marker_clears_when_the_peer_goes_gone() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 3);
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        ingress.step(t0, Some(&encode_ping(2_000, 0, false, Some(3))));
        assert!(marker(&state));

        ingress.step(t0 + timeout, None);
        assert!(
            !marker(&state),
            "a peer timeout clears the non-terminal winner marker"
        );
    }

    #[test]
    fn a_different_epoch_non_conflicting_rebind_clears_the_winner_marker() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 3);
        let t0 = Instant::now();

        ingress.step(t0, Some(&encode_ping(2_000, 0, false, Some(3))));
        assert!(marker(&state));

        // A different adopted epoch binds a non-conflicting seat: the marker clears.
        ingress.step(t0, Some(&encode_ping(3_000, 0, false, Some(1))));
        assert_eq!(ingress.peer_seat, Some(1));
        assert!(
            !marker(&state),
            "a different-epoch non-conflicting binding clears the marker"
        );
    }

    #[test]
    fn an_equal_epoch_recovery_does_not_recreate_a_cleared_winner_marker() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 3);
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        ingress.step(t0, Some(&encode_ping(2_000, 0, false, Some(3))));
        assert!(marker(&state));

        // Gone clears the marker.
        ingress.step(t0 + timeout, None);
        assert!(!marker(&state));

        // An equal-epoch recovery retains the still-conflicting binding but must NOT re-create the
        // cleared marker (same-epoch claims are ignored at binding time).
        ingress.step(t0 + timeout * 2, Some(&encode_ping(2_000, 1, false, None)));
        assert_eq!(
            ingress.peer_seat,
            Some(3),
            "the conflicting binding survives"
        );
        assert!(
            !marker(&state),
            "the cleared marker is not recreated on equal-epoch recovery"
        );
    }

    #[test]
    fn a_different_epoch_conflicting_rebind_re_evaluates_the_conflict() {
        let (mut ingress, _playout, state) = conflict_ingress(1_000, 3);
        let t0 = Instant::now();

        // A non-conflicting binding leaves the marker clear.
        ingress.step(t0, Some(&encode_ping(2_000, 0, false, Some(1))));
        assert!(!marker(&state));

        // A different adopted epoch binds a conflicting claim with a higher key: the binding site
        // re-evaluates and sets the winner marker.
        ingress.step(t0, Some(&encode_ping(3_000, 0, false, Some(3))));
        assert_eq!(ingress.peer_seat, Some(3));
        assert!(
            marker(&state),
            "a different-epoch conflicting rebind re-sets the marker"
        );
    }

    #[test]
    fn seat_conflict_message_names_the_seat_and_the_fix() {
        assert_eq!(
            seat_conflict_message(4),
            "Seat 4 is already claimed by the peer. Choose a different --seat, or omit it to take a default seat."
        );
    }
}
