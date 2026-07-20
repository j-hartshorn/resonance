use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::audio::playback::{PlayoutProducer, ResetControl};
use crate::audio::resample::StreamResampler;
use crate::net::protocol::{Packet, decode, encode_audio, encode_ping};
use crate::net::session::{Connection, Session, Transition, Verdict};
use crate::tuning::{
    AUDIO_FRAME_MS, DRY_LANE_SCALE, MIN_RING_CAPACITY, PING_INTERVAL_MS, samples_at_rate,
};

const READ_TIMEOUT: Duration = Duration::from_millis(10);
const RECV_BUF_LEN: usize = 64 * 1024;
const POP_CHUNK: usize = 2048;
const EVENT_RING_CAPACITY: usize = 64;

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
}

#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) outbound_overflows: AtomicU64,
    pub(crate) playout_overflows: AtomicU64,
    pub(crate) malformed: AtomicU64,
    pub(crate) stale: AtomicU64,
}

#[derive(Default)]
struct PublishedState {
    connection: AtomicU8,
    peer_muted: AtomicBool,
    ever_gone: AtomicBool,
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

    // Terminal: once set the thread never sends another datagram of either type this process.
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

pub(crate) fn start(
    port: u16,
    peer: SocketAddr,
    capture_rate: u32,
    output_rate: u32,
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
    let send_stopped = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let ingress = Ingress {
        session: Session::default(),
        resampler: None,
        last_rate: None,
        output_rate,
        playout,
        reset,
        counters: counters.clone(),
        events: events_prod,
        state: state.clone(),
        scratch: Vec::new(),
        quintets: Vec::new(),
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
    let frame_len = samples_at_rate(AUDIO_FRAME_MS, capture_rate);
    let ping_interval = Duration::from_millis(PING_INTERVAL_MS);
    let mut audio_seq: u64 = 0;
    let mut ping_seq: u64 = 0;
    let mut last_ping: Option<Instant> = None;
    let mut last_pinged_mute = false;
    let mut prev_muted = false;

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

        // Terminal send stop (source EOF): skip all send work outright, leaving the
        // outbound ring undrained since it never resumes. Receive above stays live.
        if !send_stopped.load(Ordering::Relaxed) {
            let muted_now = muted.load(Ordering::Relaxed);
            if muted_now && !prev_muted {
                accum.clear();
            }
            prev_muted = muted_now;

            loop {
                let popped = outbound.pop_slice(&mut pop);
                accum.extend_from_slice(&pop[..popped]);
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
                    let packet = encode_audio(epoch, audio_seq, capture_rate, &accum[..frame_len]);
                    audio_seq += 1;
                    let _ = socket.send_to(&packet, peer);
                }
                accum.drain(..frame_len);
            }

            let muted_now = muted.load(Ordering::Relaxed);
            if (muted_now != last_pinged_mute
                || last_ping.is_none_or(|last| now.duration_since(last) >= ping_interval))
                && !send_stopped.load(Ordering::Relaxed)
            {
                let packet = encode_ping(epoch, ping_seq, muted_now, None);
                ping_seq += 1;
                let _ = socket.send_to(&packet, peer);
                last_ping = Some(now);
                last_pinged_mute = muted_now;
            }
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }
    }
}

struct Ingress {
    session: Session,
    resampler: Option<StreamResampler>,
    last_rate: Option<u32>,
    output_rate: u32,
    playout: PlayoutProducer,
    reset: ResetControl,
    counters: Arc<Counters>,
    events: HeapProd<PeerEvent>,
    state: Arc<PublishedState>,
    scratch: Vec<f32>,
    quintets: Vec<[f32; 5]>,
}

impl Ingress {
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
                Some(packet) => {
                    let outcome = self.session.apply(&packet, now);
                    match outcome.verdict {
                        Verdict::Stale => {
                            self.counters.stale.fetch_add(1, Ordering::Relaxed);
                        }
                        Verdict::Accepted => self.accept(&packet, outcome.reset),
                    }
                    self.publish(outcome.transition, outcome.mute);
                }
            }
        }
    }

    fn accept(&mut self, packet: &Packet, reset: bool) {
        if reset {
            self.reset.bump();
            self.last_rate = None;
            self.resampler = None;
        }
        let Packet::Audio { rate, samples, .. } = packet else {
            return;
        };
        let rate = *rate;
        if !reset && self.last_rate.is_some() && self.last_rate != Some(rate) {
            self.reset.bump();
            self.resampler = None;
        }
        self.set_resampler(rate);
        self.last_rate = Some(rate);

        self.scratch.clear();
        match &mut self.resampler {
            Some(engine) => engine.push(samples, &mut self.scratch),
            None => self.scratch.extend_from_slice(samples),
        }
        self.quintets.clear();
        self.quintets.extend(self.scratch.iter().map(|&s| {
            let dry = s * DRY_LANE_SCALE;
            [dry, dry, dry, dry, dry]
        }));
        let pushed = self.playout.push_slice(&self.quintets);
        let dropped = self.quintets.len() - pushed;
        if dropped > 0 {
            self.counters
                .playout_overflows
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
    }

    fn set_resampler(&mut self, rate: u32) {
        if rate == self.output_rate {
            self.resampler = None;
            return;
        }
        match &mut self.resampler {
            Some(engine) => {
                let _ = engine.set_source_rate(rate);
            }
            None => {
                self.resampler = StreamResampler::new(rate, self.output_rate).ok();
            }
        }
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
    use crate::audio::playback::{LiveCore, live_core};
    use crate::tuning::{PEER_TIMEOUT_MS, PLAYOUT_RING_MS};
    use ringbuf::traits::Observer;

    // Every ingress-pushed lane is the same value; the dry lane carries the ingress calibration.
    fn scaled(values: &[f32]) -> Vec<f32> {
        values.iter().map(|&v| v * DRY_LANE_SCALE).collect()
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
        let counters = Arc::new(Counters::default());
        let state = Arc::new(PublishedState::default());
        let (events, events_cons) = HeapRb::<PeerEvent>::new(EVENT_RING_CAPACITY).split();
        let ingress = Ingress {
            session: Session::default(),
            resampler: None,
            last_rate: None,
            output_rate,
            playout,
            reset,
            counters: counters.clone(),
            events,
            state: state.clone(),
            scratch: Vec::new(),
            quintets: Vec::new(),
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
        let malformed = [2u8, 9]; // known version, unknown type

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
    fn stale_datagram_counts_and_adds_no_playout() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();

        ingress.step(
            t0,
            Some(&encode_audio(100, 5, 48_000, &[0.1, 0.2, 0.3, 0.4])),
        );
        assert_eq!(drain_playout(&mut playout), scaled(&[0.1, 0.2, 0.3, 0.4]));

        ingress.step(t0, Some(&encode_audio(100, 5, 48_000, &[0.9, 0.9])));
        assert_eq!(counters.stale.load(Ordering::Relaxed), 1);
        assert_eq!(drain_playout(&mut playout).len(), 0);
    }

    #[test]
    fn higher_epoch_bumps_reset_and_recreates_the_resampler() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1 << 16).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();

        ingress.step(t0, Some(&encode_audio(100, 0, 48_000, &[0.1; 8])));
        assert!(
            ingress.resampler.is_none(),
            "equal rates bypass the resampler"
        );
        let before = ingress.reset.generation();
        drain_playout(&mut playout);

        ingress.step(t0, Some(&encode_audio(200, 0, 44_100, &[0.2; 3000])));
        assert_eq!(ingress.reset.generation(), before + 1);
        assert!(
            ingress.resampler.is_some(),
            "the higher-epoch rate needs a fresh resampler"
        );
        assert!(
            !drain_playout(&mut playout).is_empty(),
            "resampled audio flows after the reset"
        );
    }

    #[test]
    fn full_playout_ring_drops_newest_and_counts() {
        let (playout_prod, _playout) = HeapRb::<[f32; 5]>::new(4).split();
        let (mut ingress, _events, counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());

        ingress.step(
            Instant::now(),
            Some(&encode_audio(1, 0, 48_000, &[0.5; 10])),
        );
        assert_eq!(counters.playout_overflows.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn sustained_stream_resamples_to_the_output_rate() {
        let (playout_prod, playout) = HeapRb::<[f32; 5]>::new(1 << 17).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();

        let frame = vec![0.1f32; 441];
        for seq in 0..100 {
            ingress.step(t0, Some(&encode_audio(100, seq, 44_100, &frame)));
        }

        let total = playout.occupied_len();
        let expected: usize = 100 * 441 * 48_000 / 44_100;
        assert!(
            expected.abs_diff(total) <= 1500,
            "expected ~{expected} resampled samples, got {total}"
        );
    }

    #[test]
    fn forward_sequence_gap_compacts_without_silence() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, _events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();

        ingress.step(t0, Some(&encode_audio(1, 0, 48_000, &[0.1, 0.2, 0.3, 0.4])));
        ingress.step(t0, Some(&encode_audio(1, 2, 48_000, &[0.5, 0.6, 0.7, 0.8])));

        assert_eq!(
            drain_playout(&mut playout),
            scaled(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]),
            "the gap compacts; no silence is inserted for the missing sequence"
        );
    }

    #[test]
    fn a_packet_at_the_timeout_boundary_takes_the_adoption_path() {
        let (playout_prod, mut playout) = HeapRb::<[f32; 5]>::new(1024).split();
        let (mut ingress, mut events, _counters, _state) =
            make_ingress(48_000, playout_prod, reset_control());
        let t0 = Instant::now();
        let timeout = Duration::from_millis(PEER_TIMEOUT_MS);

        ingress.step(t0, Some(&encode_audio(100, 9, 48_000, &[0.1; 4])));
        drain_playout(&mut playout);

        ingress.step(t0 + timeout, Some(&encode_audio(50, 0, 48_000, &[0.7; 4])));
        assert_eq!(
            drain_playout(&mut playout),
            scaled(&[0.7; 4]),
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

        ingress.step(t0, Some(&encode_audio(100, 0, 48_000, &[0.1; 4])));
        assert!(
            !state.ever_gone.load(Ordering::Relaxed),
            "a live peer has never gone"
        );

        ingress.step(t0 + timeout, None);
        assert!(
            state.ever_gone.load(Ordering::Relaxed),
            "the timeout sets the sticky flag"
        );

        ingress.step(
            t0 + timeout * 2,
            Some(&encode_audio(100, 1, 48_000, &[0.2; 4])),
        );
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

        let a = vec![0.5f32; 3000];
        ingress.step(t0, Some(&encode_audio(100, 0, 48_000, &a)));
        let mut pre = vec![9.0f32; 2000];
        renderer.render(&mut pre);
        assert!(
            pre.iter().all(|&s| s == 0.5 * DRY_LANE_SCALE),
            "the old session renders before the reset"
        );

        let b = vec![-0.5f32; 3000];
        ingress.step(t0, Some(&encode_audio(200, 0, 48_000, &b)));
        let mut after_reset = vec![9.0f32; 500];
        renderer.render(&mut after_reset);
        assert!(
            after_reset.iter().all(|&s| s == 0.0),
            "the bump discards queued A and the B pushed in the same step"
        );

        ingress.step(t0, Some(&encode_audio(200, 1, 48_000, &b)));
        let mut refilled = vec![9.0f32; 2000];
        renderer.render(&mut refilled);
        assert!(
            refilled.iter().all(|&s| s == -0.5 * DRY_LANE_SCALE),
            "fresh B renders once it refills the prebuffer"
        );

        assert!(
            after_reset.iter().chain(refilled.iter()).all(|&s| s <= 0.0),
            "no old-session sample renders after the reset"
        );
    }

    #[test]
    fn same_epoch_rate_change_discards_queued_audio_through_the_live_callback() {
        let LiveCore {
            mut renderer,
            playout,
            reset,
            ..
        } = live_core(48_000, 1, 1 << 15, 1 << 16, 1 << 16);
        let (mut ingress, _events, _counters, _state) = make_ingress(48_000, playout, reset);
        let t0 = Instant::now();

        // Old rate 44.1 kHz (resampled), marker A > 0.
        let a = vec![0.5f32; 441];
        for seq in 0..20 {
            ingress.step(t0, Some(&encode_audio(100, seq, 44_100, &a)));
        }
        let mut pre = vec![9.0f32; 2000];
        renderer.render(&mut pre);
        assert!(
            pre.iter().any(|&s| s > 0.1),
            "the old-rate stream renders before the change"
        );

        // Same epoch, new rate 48 kHz (bypass), marker B < 0.
        let b = vec![-0.5f32; 3000];
        ingress.step(t0, Some(&encode_audio(100, 20, 48_000, &b)));
        let mut after = vec![9.0f32; 500];
        renderer.render(&mut after);
        assert!(
            after.iter().all(|&s| s == 0.0),
            "the bump discards queued old-rate audio"
        );

        ingress.step(t0, Some(&encode_audio(100, 21, 48_000, &b)));
        let mut refilled = vec![9.0f32; 2000];
        renderer.render(&mut refilled);
        assert!(
            refilled.iter().all(|&s| s == -0.5 * DRY_LANE_SCALE),
            "fresh new-rate audio renders once it refills the prebuffer"
        );

        assert!(
            after.iter().chain(refilled.iter()).all(|&s| s < 0.25),
            "no old-rate sample survives the change"
        );
    }

    fn bind_loopback() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    fn loopback_dest(handle: &NetworkHandle) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, handle.local_addr().port()))
    }

    fn start_handle(peer: SocketAddr, capture_rate: u32) -> NetworkHandle {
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
            let frame_len = samples_at_rate(AUDIO_FRAME_MS, capture_rate);

            handle.push_samples(&vec![0.25f32; frame_len * 6]);
            let packets = collect_for(&peer, Duration::from_millis(500));

            let mut audio_seqs = Vec::new();
            let mut ping_seqs = Vec::new();
            let mut epoch_seen = None;
            for raw in &packets {
                assert_eq!(raw[0], 2, "version byte");
                match decode(raw).unwrap() {
                    Packet::Audio {
                        epoch,
                        sequence,
                        rate,
                        samples,
                    } => {
                        assert_eq!(raw[1], 1, "audio type byte");
                        assert_eq!(rate, capture_rate, "declared rate matches capture");
                        assert_eq!(samples.len(), frame_len, "one AUDIO_FRAME_MS per frame");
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
    fn stop_sending_silences_audio_and_pings() {
        let peer = bind_loopback();
        let mut handle = start_handle(peer.local_addr().unwrap(), 48_000);
        let frame_len = samples_at_rate(AUDIO_FRAME_MS, 48_000);

        handle.push_samples(&vec![0.2f32; frame_len * 4]);
        let before = collect_for(&peer, Duration::from_millis(150));
        assert!(
            before.iter().any(|p| is_audio(p)),
            "audio flows before the stop"
        );

        // muted stays false (the default): stop-sending must win over the unmuted flag.
        assert!(!handle.muted());
        handle.stop_sending();

        let settle = READ_TIMEOUT.as_millis() as u64 + PING_INTERVAL_MS;
        let _ = collect_for(&peer, Duration::from_millis(settle));

        handle.push_samples(&vec![0.2f32; frame_len * 4]);
        let after = collect_for(&peer, Duration::from_millis(PING_INTERVAL_MS * 3));
        assert!(
            after.is_empty(),
            "no datagram of either type after stop-sending, even with fresh samples"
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
            playout_prod,
            reset_control(),
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();

        assert!(
            wait_for_flagged_ping(&peer, false, Duration::from_secs(2)),
            "the thread is running once its startup ping arrives"
        );
        let valid = encode_audio(1, 0, 48_000, &[0.5; 8]);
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
    fn a_large_valid_datagram_arrives_whole() {
        let peer = bind_loopback();
        let (playout_prod, playout) = HeapRb::<[f32; 5]>::new(1 << 15).split();
        let handle = start(
            0,
            peer.local_addr().unwrap(),
            48_000,
            48_000,
            playout_prod,
            reset_control(),
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();

        // macOS caps UDP sends at net.inet.udp.maxdgram = 9,216 bytes, so 9,214 is the largest
        // protocol-valid audio datagram sendable here; it still defeats 1500/2048/4096/8192 truncation.
        let samples = vec![0.1f32; 2298];
        let datagram = encode_audio(7, 0, 48_000, &samples);
        assert_eq!(datagram.len(), 9_214);
        peer.send_to(&datagram, loopback_dest(&handle)).unwrap();

        let start = Instant::now();
        let mut got = 0;
        while start.elapsed() < Duration::from_secs(2) {
            got = playout.occupied_len();
            if got >= samples.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            got, 2298,
            "the whole datagram resamples 1:1 into the playout ring"
        );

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
}
