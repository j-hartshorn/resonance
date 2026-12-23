use std::fmt;
use std::fs::File;
use std::future::poll_fn;
use std::io::{self, Read};
use std::net::{
    Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use futures::{StreamExt as _, stream::FuturesUnordered};
use if_addrs::{IfAddr, Ifv4Addr};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use rustix::io::Errno;
use str0m::IceCreds;
use str0m::net::{Protocol, Transmit};
use tokio::io::ReadBuf;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant as TokioInstant, sleep_until};

use crate::audio::brir::Brirs;
use crate::audio::playback::{PlayoutProducer, ResetControl};
use crate::net::peer_audio::{InboundInput, InboundRenderer};
use crate::tuning::MIN_RING_CAPACITY;

use super::Role;
#[cfg(test)]
use super::bootstrap::test_reservation;
use super::bootstrap::{
    Accepted, Admission, BootstrapServer, ConnectionLimit, Error as BootstrapError, JoinOutcome,
    Joiner as BootstrapJoiner, MinterOutcome, Occupancy, RESERVATION_TIMEOUT, Refusal,
    RejectReason, Reservation, ReservationLease,
};
use super::capability::{self, Capability, Cleanup, FileError, MAX_URI_LEN};
use super::diagnostic::{
    BootstrapResult, Diagnosed, Diagnostic, EndpointOutcome, SocketKind, Stamped, WorkerExit,
};
use super::engine::{DatagramErrorClass, Engine, EngineEvent, EngineOptions};
use super::identity::Identity;
use super::peer_media::{FINGERPRINT_LEN, MAX_HOSTS, PeerMedia};
use super::reply::{self, MAX_REPLY_LEN, Reply};
use super::sdp::{self, ValidatedAnswer, ValidatedOffer};
use super::stun::{self, RequestId};

const COMMAND_SAMPLE_CHUNK: usize = 2048;
const EVENT_RING_CAPACITY: usize = 64;
const DIAGNOSTIC_RING_CAPACITY: usize = 256;
// str0m's 34 KB engine is copied at every call level in unoptimised builds, which outgrows 2 MB.
const WORKER_STACK: usize = 8 * 1024 * 1024;
const RECEIVE_BUFFER_LEN: usize = 64 * 1024;
const MAX_ADDRESSES: usize = 16;
#[cfg(not(test))]
const PUBLIC_REFRESH: Duration = Duration::from_secs(15);
#[cfg(test)]
const PUBLIC_REFRESH: Duration = Duration::from_millis(50);
const PUBLIC_RECHECK: Duration = Duration::from_secs(6);
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
const REPLY_LIFETIME: Duration = Duration::from_secs(10 * 60);

pub(crate) const DEFAULT_STUN_SERVERS: [&str; 2] =
    ["stun.cloudflare.com:3478", "stun.l.google.com:19302"];

type AttemptId = u64;
type RoleId = u64;

const NO_SEAT: u8 = u8::MAX;
const CAPTURE_DROPPED: AttemptId = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ConnectionState {
    Idle = 0,
    Waiting = 1,
    SecureReady = 2,
    Closed = 3,
    Failed = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum WorkerErrorCategory {
    Configuration = 1,
    Signalling = 2,
    Routing = 3,
    Protocol = 4,
    Engine = 5,
    Io = 6,
    Panic = 7,
    Timeout = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerError {
    pub(crate) category: WorkerErrorCategory,
    pub(crate) message: &'static str,
    pub(crate) errno: Option<i32>,
}

impl fmt::Display for WorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for WorkerError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerEvent {
    Waiting {
        attempt_id: AttemptId,
    },
    SecureReady {
        attempt_id: AttemptId,
        local_seat: u8,
        peer_seat: u8,
        peer_muted: bool,
    },
    PeerMuted {
        attempt_id: AttemptId,
        muted: bool,
    },
    Closed {
        attempt_id: AttemptId,
    },
    Failed {
        attempt_id: AttemptId,
        error: WorkerError,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum LocalAddresses {
    Fixed(Vec<Ipv4Addr>),
    Discovered,
}

impl LocalAddresses {
    fn current(&self) -> Result<Vec<Ipv4Addr>, DirectError> {
        match self {
            Self::Fixed(addresses) => Ok(addresses.clone()),
            Self::Discovered => discover_ipv4_addresses(),
        }
    }

    fn default_route(&self) -> Option<Ipv4Addr> {
        match self {
            Self::Fixed(addresses) => addresses.first().copied(),
            Self::Discovered => default_route_address().filter(|address| !address.is_loopback()),
        }
    }
}

impl From<Vec<Ipv4Addr>> for LocalAddresses {
    fn from(addresses: Vec<Ipv4Addr>) -> Self {
        Self::Fixed(addresses)
    }
}

pub(crate) struct SessionInput {
    pub(crate) local_addresses: LocalAddresses,
    pub(crate) capture_rate: u32,
    pub(crate) output_rate: u32,
    pub(crate) brirs: Brirs,
    pub(crate) playout: PlayoutProducer,
    pub(crate) reset: ResetControl,
    pub(crate) playout_overflows: Arc<AtomicU64>,
    pub(crate) stun_servers: Vec<String>,
}

impl SessionInput {
    fn into_worker(self) -> WorkerInput {
        WorkerInput {
            local_addresses: self.local_addresses,
            capture_rate: self.capture_rate,
            output_rate: self.output_rate,
            brirs: self.brirs,
            playout: self.playout,
            reset: self.reset,
            playout_overflows: self.playout_overflows,
            stun_servers: self.stun_servers,
        }
    }
}

pub(super) struct WorkerInput {
    pub(super) local_addresses: LocalAddresses,
    pub(super) capture_rate: u32,
    pub(super) output_rate: u32,
    pub(super) brirs: Brirs,
    pub(super) playout: PlayoutProducer,
    pub(super) reset: ResetControl,
    pub(super) playout_overflows: Arc<AtomicU64>,
    pub(super) stun_servers: Vec<String>,
}

#[derive(Clone, Copy)]
struct PublicRoute {
    server: SocketAddr,
    address: SocketAddrV4,
}

struct PublishedState {
    attempt_id: AtomicU64,
    role_id: AtomicU64,
    capture_admission: AtomicU64,
    secure_attempt: AtomicU64,
    connection: AtomicU8,
    local_muted: AtomicBool,
    peer_muted: AtomicBool,
    gaps: AtomicU64,
    receive_errors: AtomicU64,
    send_failures: AtomicU64,
    dropped_diagnostics: AtomicU64,
    error: AtomicU8,
    local_seat: AtomicU8,
    peer_seat: AtomicU8,
    peer_address: Mutex<Option<SocketAddr>>,
    interrupted: AtomicBool,
    contacted: AtomicBool,
    public_changed: AtomicBool,
}

impl PublishedState {
    fn new() -> Self {
        Self {
            attempt_id: AtomicU64::new(u64::MAX),
            role_id: AtomicU64::new(u64::MAX),
            capture_admission: AtomicU64::new(CAPTURE_DROPPED),
            secure_attempt: AtomicU64::new(CAPTURE_DROPPED),
            connection: AtomicU8::new(ConnectionState::Idle as u8),
            local_muted: AtomicBool::new(false),
            peer_muted: AtomicBool::new(false),
            gaps: AtomicU64::new(0),
            receive_errors: AtomicU64::new(0),
            send_failures: AtomicU64::new(0),
            dropped_diagnostics: AtomicU64::new(0),
            error: AtomicU8::new(0),
            local_seat: AtomicU8::new(NO_SEAT),
            peer_seat: AtomicU8::new(NO_SEAT),
            peer_address: Mutex::new(None),
            interrupted: AtomicBool::new(false),
            contacted: AtomicBool::new(false),
            public_changed: AtomicBool::new(false),
        }
    }

    fn connection(&self) -> ConnectionState {
        match self.connection.load(Ordering::Acquire) {
            1 => ConnectionState::Waiting,
            2 => ConnectionState::SecureReady,
            3 => ConnectionState::Closed,
            4 => ConnectionState::Failed,
            _ => ConnectionState::Idle,
        }
    }

    fn attempt_id(&self) -> AttemptId {
        self.attempt_id.load(Ordering::Acquire)
    }

    fn role_id(&self) -> RoleId {
        self.role_id.load(Ordering::Acquire)
    }

    fn capture_admission(&self) -> Option<AttemptId> {
        let attempt_id = self.capture_admission.load(Ordering::Acquire);
        (attempt_id != CAPTURE_DROPPED).then_some(attempt_id)
    }

    fn invalidate_capture(&self) {
        self.capture_admission
            .store(CAPTURE_DROPPED, Ordering::Release);
    }

    fn publish_capture_admission(&self, attempt_id: AttemptId) {
        debug_assert_ne!(attempt_id, CAPTURE_DROPPED);
        self.capture_admission.store(attempt_id, Ordering::Release);
    }

    fn attempt_reached_secure(&self, attempt_id: AttemptId) -> bool {
        self.secure_attempt.load(Ordering::Acquire) == attempt_id
    }

    fn reset_role(&self, attempt_id: AttemptId, role_id: RoleId, role: Option<Role>) {
        self.invalidate_capture();
        self.clear_peer_address();
        self.interrupted.store(false, Ordering::Release);
        self.contacted.store(false, Ordering::Release);
        self.peer_muted.store(false, Ordering::Release);
        self.gaps.store(0, Ordering::Release);
        self.error.store(0, Ordering::Release);
        self.local_seat
            .store(role.map_or(NO_SEAT, Role::local_seat), Ordering::Release);
        self.peer_seat.store(
            role.map_or(NO_SEAT, Role::expected_peer_seat),
            Ordering::Release,
        );
        self.attempt_id.store(attempt_id, Ordering::Release);
        self.role_id.store(role_id, Ordering::Release);
        self.connection.store(
            role.map_or(ConnectionState::Idle, |_| ConnectionState::Waiting) as u8,
            Ordering::Release,
        );
    }

    fn fail(&self, error: WorkerError) {
        self.invalidate_capture();
        self.clear_peer_address();
        self.error.store(error.category as u8, Ordering::Release);
        self.connection
            .store(ConnectionState::Failed as u8, Ordering::Release);
    }

    fn error(&self) -> Option<WorkerError> {
        let category = match self.error.load(Ordering::Acquire) {
            1 => WorkerErrorCategory::Configuration,
            2 => WorkerErrorCategory::Signalling,
            3 => WorkerErrorCategory::Routing,
            4 => WorkerErrorCategory::Protocol,
            5 => WorkerErrorCategory::Engine,
            6 => WorkerErrorCategory::Io,
            7 => WorkerErrorCategory::Panic,
            8 => WorkerErrorCategory::Timeout,
            _ => return None,
        };
        Some(error(category))
    }

    fn peer_address(&self) -> Option<SocketAddr> {
        *self
            .peer_address
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn publish_peer_address(&self, address: SocketAddr) {
        *self
            .peer_address
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(address);
    }

    fn clear_peer_address(&self) {
        *self
            .peer_address
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

pub(crate) struct MintedCapability {
    capability: Capability,
}

impl MintedCapability {
    pub(crate) fn uri(&self) -> String {
        self.capability.to_uri()
    }

    pub(crate) fn replace_file(&self, destination: &Path) -> Result<(), FileError> {
        self.capability.replace_file(destination)
    }

    pub(crate) fn cleanup_file(&self, destination: &Path) -> Result<Cleanup, FileError> {
        self.capability.cleanup_file(destination)
    }

    #[cfg(test)]
    pub(crate) fn endpoint(&self) -> SocketAddr {
        self.capability.endpoints()[0].into()
    }
}

impl fmt::Debug for MintedCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MintedCapability(<redacted>)")
    }
}

impl fmt::Display for MintedCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted minted capability>")
    }
}

pub(crate) struct ReplyCode {
    text: String,
    expires: Instant,
}

impl ReplyCode {
    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    pub(crate) fn expires(&self) -> Instant {
        self.expires
    }

    pub(crate) fn replace_file(&self, destination: &Path) -> Result<(), FileError> {
        capability::replace_file(&self.text, destination, || {})
    }

    pub(crate) fn cleanup_file(&self, destination: &Path) -> Result<Cleanup, FileError> {
        capability::cleanup_file(&self.text, destination, |_| {}, |_| {})
    }
}

impl fmt::Debug for ReplyCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ReplyCode(<redacted>)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyError {
    Invalid,
    Busy,
    Full,
    NotListening,
    Setup,
}

impl fmt::Display for ReplyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "reply code does not belong to this link",
            Self::Busy => "someone else is joining",
            Self::Full => "room is full",
            Self::NotListening => "no link is waiting for a reply",
            Self::Setup => "reply code could not be used",
        })
    }
}

impl std::error::Error for ReplyError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectError {
    Configuration,
    SecurelyConnected,
    Worker(WorkerError),
}

impl fmt::Display for DirectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration => formatter.write_str("direct session setup failed"),
            Self::SecurelyConnected => {
                formatter.write_str("direct role change refused while securely connected")
            }
            Self::Worker(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for DirectError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JoinError {
    InvalidCapability,
    SecurelyConnected,
    Busy,
    Full,
    Rejected(RejectReason),
    UnexpectedPeer,
    Unreachable,
    TimedOut,
    Setup,
}

impl fmt::Display for JoinError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidCapability => "invalid direct-link capability",
            Self::SecurelyConnected => "direct role change refused while securely connected",
            Self::Busy => "direct-link seat is provisionally reserved",
            Self::Full => "direct-link room is full",
            Self::Rejected(_) => "direct-link offer was rejected",
            Self::UnexpectedPeer => {
                "direct-link answer came from someone other than the link's owner"
            }
            Self::Unreachable => "direct-link endpoint is unreachable",
            Self::TimedOut => "direct-link setup timed out",
            Self::Setup => "direct-link setup failed",
        })
    }
}

impl std::error::Error for JoinError {}

pub(crate) struct DirectHandle {
    worker: Option<Handle>,
    pending: Option<Pending>,
    strict_router: bool,
    signalling: Option<SignallingThread>,
    capability: Option<Capability>,
    diagnostics: Vec<Stamped>,
}

impl DirectHandle {
    pub(crate) fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
        self.worker_mut()?.push_samples(samples)
    }

    pub(crate) fn push_samples_lossless(&mut self, samples: &[f32]) -> Result<usize, WorkerError> {
        self.worker_mut()?.push_samples_lossless(samples)
    }

    pub(crate) fn set_muted(&self, muted: bool) -> Result<(), WorkerError> {
        self.worker()?.set_muted(muted)
    }

    pub(crate) fn finish(&mut self) -> Result<(), WorkerError> {
        self.worker_mut()?.finish()
    }

    pub(crate) fn connection(&self) -> ConnectionState {
        self.worker
            .as_ref()
            .map_or(ConnectionState::Closed, Handle::connection)
    }

    pub(crate) fn attempt_id(&self) -> AttemptId {
        self.worker.as_ref().map_or(0, Handle::attempt_id)
    }

    pub(crate) fn attempt_reached_secure(&self, attempt_id: AttemptId) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.attempt_reached_secure(attempt_id))
    }

    pub(crate) fn local_seat(&self) -> u8 {
        self.worker.as_ref().map_or(0, Handle::local_seat)
    }

    pub(crate) fn peer_seat(&self) -> u8 {
        self.worker.as_ref().map_or(0, Handle::peer_seat)
    }

    pub(crate) fn muted(&self) -> bool {
        self.worker.as_ref().is_some_and(Handle::muted)
    }

    pub(crate) fn peer_muted(&self) -> bool {
        self.worker.as_ref().is_some_and(Handle::peer_muted)
    }

    pub(crate) fn peer_address(&self) -> Option<SocketAddr> {
        self.worker.as_ref().and_then(Handle::peer_address)
    }

    pub(crate) fn gaps(&self) -> u64 {
        self.worker.as_ref().map_or(0, Handle::gaps)
    }

    pub(crate) fn outbound_overflows(&self) -> u64 {
        self.worker.as_ref().map_or(0, Handle::outbound_overflows)
    }

    pub(crate) fn playout_overflows(&self) -> u64 {
        self.worker.as_ref().map_or(0, Handle::playout_overflows)
    }

    pub(crate) fn receive_errors(&self) -> u64 {
        self.worker.as_ref().map_or(0, Handle::receive_errors)
    }

    pub(crate) fn send_failures(&self) -> u64 {
        self.worker.as_ref().map_or(0, Handle::send_failures)
    }

    pub(crate) fn worker_error(&self) -> Option<WorkerError> {
        self.worker.as_ref().and_then(Handle::worker_error)
    }

    pub(crate) fn drain_events(&mut self) -> Vec<WorkerEvent> {
        self.worker
            .as_mut()
            .map_or_else(Vec::new, Handle::drain_events)
    }

    pub(crate) fn drain_diagnostics(&mut self) -> Vec<Stamped> {
        let mut diagnostics = std::mem::take(&mut self.diagnostics);
        if let Some(worker) = self.worker.as_mut() {
            diagnostics.extend(worker.drain_diagnostics());
        }
        diagnostics.sort_by_key(|stamped| stamped.at);
        diagnostics
    }

    pub(crate) fn stop_signalling(&mut self) -> Result<(), WorkerError> {
        self.signalling
            .take()
            .map_or(Ok(()), SignallingThread::shutdown)
    }

    pub(crate) fn activate_minter(&mut self) -> Result<MintedCapability, DirectError> {
        self.begin_minter()?;
        match self.wait_for_activation() {
            Some(Activation::Minted(result)) => result,
            _ => Err(DirectError::Configuration),
        }
    }

    pub(crate) fn activate_joiner(&mut self, uri: &str) -> Result<(), JoinError> {
        self.begin_joiner(uri)?;
        match self.wait_for_activation() {
            Some(Activation::Joined { result, .. }) => result,
            _ => Err(JoinError::Setup),
        }
    }

    pub(crate) fn create_reply(&mut self, uri: &str) -> Result<ReplyCode, JoinError> {
        self.create_reply_for(uri, REPLY_LIFETIME)
    }

    fn create_reply_for(&mut self, uri: &str, lifetime: Duration) -> Result<ReplyCode, JoinError> {
        self.begin_reply_for(uri, lifetime)?;
        match self.wait_for_activation() {
            Some(Activation::Replied(result)) => result,
            _ => Err(JoinError::Setup),
        }
    }

    pub(crate) fn begin_minter(&mut self) -> Result<(), DirectError> {
        if !self.retire_role_for_switch().map_err(DirectError::Worker)? {
            return Err(DirectError::SecurelyConnected);
        }
        let worker = self.worker().map_err(DirectError::Worker)?;
        let default_route = worker.address_source.default_route();
        let Diagnosed {
            value: pairs,
            diagnostics,
        } = bind_current(&worker.address_source, bind_socket_pairs);
        let route = pairs.map(|pairs| {
            let (sockets, listeners) = pairs.into_iter().unzip();
            (
                RouteLookup::start(sockets, default_route, &worker.stun_servers),
                listeners,
            )
        });
        self.diagnostics.extend(diagnostics);
        let (lookup, listeners) = route?;
        self.pending = Some(Pending::Mint { lookup, listeners });
        Ok(())
    }

    pub(crate) fn begin_joiner(&mut self, uri: &str) -> Result<(), JoinError> {
        let link = Capability::parse(uri).map_err(|_| JoinError::InvalidCapability)?;
        if !self
            .retire_role_for_switch()
            .map_err(|_| JoinError::Setup)?
        {
            return Err(JoinError::SecurelyConnected);
        }
        self.diagnostics.push(Stamped::now(Diagnostic::JoinStarted(
            link.endpoints().to_vec(),
        )));
        let worker = self.worker.as_mut().ok_or(JoinError::Setup)?;
        let Diagnosed {
            value: sockets,
            diagnostics,
        } = bind_current(&worker.address_source, bind_udp_for_setup);
        self.diagnostics.extend(diagnostics);
        let sockets = sockets.map_err(|_| JoinError::Setup)?;
        let dial = worker
            .activate_role(Role::Joiner, sockets, None, EngineStart::Eager)
            .map_err(|_| JoinError::Setup)
            .and_then(|()| Dial::start(worker, BootstrapJoiner::new(link.clone())));
        match dial {
            Ok(dial) => {
                self.pending = Some(Pending::Join { dial, link });
                Ok(())
            }
            Err(join_error) => {
                let _ = worker.retire_role();
                Err(join_error)
            }
        }
    }

    pub(crate) fn begin_reply(&mut self, uri: &str) -> Result<(), JoinError> {
        self.begin_reply_for(uri, REPLY_LIFETIME)
    }

    fn begin_reply_for(&mut self, uri: &str, lifetime: Duration) -> Result<(), JoinError> {
        let link = Capability::parse(uri).map_err(|_| JoinError::InvalidCapability)?;
        if !self
            .retire_role_for_switch()
            .map_err(|_| JoinError::Setup)?
        {
            return Err(JoinError::SecurelyConnected);
        }
        let worker = self.worker.as_ref().ok_or(JoinError::Setup)?;
        let default_route = worker.address_source.default_route();
        let Diagnosed {
            value: sockets,
            diagnostics,
        } = bind_current(&worker.address_source, bind_udp_for_setup);
        let lookup =
            sockets.map(|sockets| RouteLookup::start(sockets, default_route, &worker.stun_servers));
        self.diagnostics.extend(diagnostics);
        self.pending = Some(Pending::Reply {
            lookup: lookup.map_err(|_| JoinError::Setup)?,
            link,
            lifetime,
        });
        Ok(())
    }

    pub(crate) fn is_activating(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn poll_activation(&mut self) -> Option<Activation> {
        let ready = self.pending.as_ref()?.is_ready();
        ready.then(|| self.wait_for_activation()).flatten()
    }

    fn wait_for_activation(&mut self) -> Option<Activation> {
        Some(match self.pending.take()? {
            Pending::Mint { lookup, listeners } => {
                let route = lookup.finish();
                Activation::Minted(match route {
                    Some(route) => self.finish_minter(route, listeners),
                    None => Err(DirectError::Configuration),
                })
            }
            Pending::Join { dial, link } => {
                let Diagnosed { value, diagnostics } = dial.finish();
                let route_absent = value.is_err() && direct_route_absent(&diagnostics);
                self.diagnostics.extend(diagnostics);
                let result = match value {
                    Ok(outcome) => self.finish_joiner(outcome, link),
                    Err(join_error) => {
                        let _ = self.worker_mut().and_then(Handle::retire_role);
                        Err(join_error)
                    }
                };
                Activation::Joined {
                    result,
                    route_absent,
                }
            }
            Pending::Reply {
                lookup,
                link,
                lifetime,
            } => {
                let route = lookup.finish();
                Activation::Replied(match route {
                    Some(route) => self.finish_reply(route, link, lifetime),
                    None => Err(JoinError::Setup),
                })
            }
        })
    }

    fn finish_minter(
        &mut self,
        route: LocalRoute,
        listeners: Vec<StdTcpListener>,
    ) -> Result<MintedCapability, DirectError> {
        let default_route = route.default_route;
        let (sockets, public) = self.adopt_route(route);
        let endpoints = listener_endpoints(&listeners)?;
        let worker = self
            .worker
            .as_mut()
            .ok_or(DirectError::Worker(error(WorkerErrorCategory::Engine)))?;
        worker
            .activate_role(Role::Minter, sockets, public, EngineStart::Dormant)
            .map_err(DirectError::Worker)?;
        worker.default_route = default_route;
        let activated = worker.mint(endpoints).and_then(|capability| {
            SignallingThread::spawn(listeners, capability.clone(), worker.control())
                .map(|signalling| (capability, signalling))
        });
        match activated {
            Ok((capability, signalling)) => {
                self.signalling = Some(signalling);
                self.capability = Some(capability.clone());
                self.diagnostics
                    .push(Stamped::now(Diagnostic::LinkEndpoints(
                        capability.endpoints().to_vec(),
                    )));
                Ok(MintedCapability { capability })
            }
            Err(error) => {
                let _ = worker.retire_role();
                Err(error)
            }
        }
    }

    fn finish_joiner(&mut self, outcome: JoinOutcome, link: Capability) -> Result<(), JoinError> {
        let worker = self.worker.as_mut().ok_or(JoinError::Setup)?;
        let applied = apply_join_outcome(worker, outcome, link.media().fingerprint());
        if applied.is_ok() {
            self.capability = Some(link);
        } else {
            let _ = worker.retire_role();
        }
        applied
    }

    fn finish_reply(
        &mut self,
        route: LocalRoute,
        link: Capability,
        lifetime: Duration,
    ) -> Result<ReplyCode, JoinError> {
        let default_route = route.default_route;
        let (sockets, public) = self.adopt_route(route);
        let worker = self.worker.as_mut().ok_or(JoinError::Setup)?;
        match worker.await_reply_contact(link.clone(), sockets, public, lifetime) {
            Ok(code) => {
                worker.default_route = default_route;
                self.capability = Some(link);
                self.diagnostics
                    .push(Stamped::now(Diagnostic::ReplyCreated));
                Ok(code)
            }
            Err(_) => {
                let _ = worker.retire_role();
                Err(JoinError::Setup)
            }
        }
    }

    fn adopt_route(&mut self, route: LocalRoute) -> (Vec<StdUdpSocket>, Option<PublicRoute>) {
        self.strict_router = route.differs_by_server;
        self.diagnostics.extend(route.diagnostic);
        (route.sockets, route.public)
    }

    pub(crate) fn strict_router(&self) -> bool {
        self.strict_router
    }

    pub(crate) fn interrupted(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.state.interrupted.load(Ordering::Acquire))
    }

    pub(crate) fn contacted(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.state.contacted.load(Ordering::Acquire))
    }

    pub(crate) fn lacks_public_address(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(Handle::lacks_public_address)
    }

    pub(crate) fn network_changed(&self) -> bool {
        self.worker.as_ref().is_some_and(Handle::network_changed)
    }

    pub(crate) fn accept_reply(&mut self, code: &str) -> Result<AttemptId, ReplyError> {
        let result = self.try_accept_reply(code, RESERVATION_TIMEOUT);
        if let Err(reason) = result {
            self.diagnostics
                .push(Stamped::now(Diagnostic::ReplyRefused(reason)));
        }
        result
    }

    fn try_accept_reply(&self, code: &str, timeout: Duration) -> Result<AttemptId, ReplyError> {
        let (Some(link), Some(signalling)) = (&self.capability, &self.signalling) else {
            return Err(ReplyError::NotListening);
        };
        let reply = Reply::parse(code, link).map_err(|_| ReplyError::Invalid)?;
        let offer = sdp::rebuild_offer(
            reply.media(),
            &reply.credentials(link, Role::Joiner),
            reply.mids(),
        );
        let worker = self.worker().map_err(|_| ReplyError::Setup)?;
        let (sender, receiver) = sync_channel(1);
        worker
            .send(Command::AcceptReply {
                role_id: worker.state.role_id(),
                admission: signalling.admission.clone(),
                timeout,
                offer,
                credentials: reply.credentials(link, Role::Minter),
                reply: sender,
            })
            .map_err(|_| ReplyError::Setup)?;
        receive_reply(receiver).map_err(|_| ReplyError::Setup)?
    }

    pub(crate) fn retire_role(&mut self) -> Result<(), WorkerError> {
        self.pending = None;
        let signalling_result = self.stop_signalling();
        self.capability = None;
        let worker_result = self.worker_mut()?.retire_role();
        signalling_result.and(worker_result)
    }

    fn retire_role_for_switch(&mut self) -> Result<bool, WorkerError> {
        self.pending = None;
        let retirement = match self.worker_mut()?.retire_role_unless_secure() {
            Ok(retirement) => retirement,
            Err(worker_error) => {
                let signalling_result = self.stop_signalling();
                self.capability = None;
                return signalling_result.and(Err(worker_error));
            }
        };
        match retirement {
            ConditionalRetire::RefusedSecure => Ok(false),
            ConditionalRetire::Attempted(worker_result) => {
                let signalling_result = self.stop_signalling();
                self.capability = None;
                signalling_result.and(worker_result)?;
                Ok(true)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_receive_errors(
        &self,
        errno: i32,
        count: usize,
    ) -> Result<(), WorkerError> {
        self.worker()?.inject_receive_errors(errno, count)
    }

    #[cfg(test)]
    fn worker_thread_id(&self) -> std::thread::ThreadId {
        self.worker
            .as_ref()
            .and_then(|worker| worker.thread.as_ref())
            .expect("worker thread remains owned")
            .thread()
            .id()
    }

    pub(crate) fn shutdown(mut self) -> Diagnosed<Result<(), WorkerError>> {
        let value = self.shutdown_inner();
        Diagnosed {
            value,
            diagnostics: self.drain_diagnostics(),
        }
    }

    fn worker(&self) -> Result<&Handle, WorkerError> {
        self.worker
            .as_ref()
            .ok_or_else(|| error(WorkerErrorCategory::Protocol))
    }

    fn worker_mut(&mut self) -> Result<&mut Handle, WorkerError> {
        self.worker
            .as_mut()
            .ok_or_else(|| error(WorkerErrorCategory::Protocol))
    }

    fn shutdown_inner(&mut self) -> Result<(), WorkerError> {
        self.pending = None;
        let signalling_result = self.stop_signalling();
        let worker_result = self.worker.take().map_or(Ok(()), |mut worker| {
            let result = worker.shutdown_inner();
            self.diagnostics.extend(worker.drain_diagnostics());
            result
        });
        signalling_result.and(worker_result)
    }
}

impl Drop for DirectHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

pub(super) struct Handle {
    capture: HeapProd<f32>,
    commands: UnboundedSender<Command>,
    events: HeapCons<WorkerEvent>,
    diagnostics: HeapCons<Stamped>,
    state: Arc<PublishedState>,
    one_session_occupancy: Arc<Mutex<Option<Occupancy>>>,
    outbound_overflows: Arc<AtomicU64>,
    playout_overflows: Arc<AtomicU64>,
    address_source: LocalAddresses,
    default_route: Option<Ipv4Addr>,
    local_addresses: Vec<SocketAddr>,
    identity: Option<Identity>,
    public: Option<PublicRoute>,
    stun_servers: Vec<String>,
    capture_finished: bool,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    pub(super) fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
        let Some(attempt_id) = self.state.capture_admission() else {
            return Ok(());
        };
        if self.capture_finished {
            return Err(error(WorkerErrorCategory::Protocol));
        }
        let pushed = self.capture.push_slice(samples);
        let dropped = samples.len() - pushed;
        if dropped > 0 {
            self.outbound_overflows
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
        if pushed > 0 {
            self.send(Command::CaptureReady {
                attempt_id,
                count: pushed,
            })?;
        }
        Ok(())
    }

    pub(super) fn push_samples_lossless(&mut self, samples: &[f32]) -> Result<usize, WorkerError> {
        let Some(attempt_id) = self.state.capture_admission() else {
            return Ok(samples.len());
        };
        if self.capture_finished {
            return Err(error(WorkerErrorCategory::Protocol));
        }
        let pushed = self.capture.push_slice(samples);
        if pushed > 0 {
            self.send(Command::CaptureReady {
                attempt_id,
                count: pushed,
            })?;
        }
        Ok(pushed)
    }

    pub(super) fn set_muted(&self, muted: bool) -> Result<(), WorkerError> {
        let previous = self.state.local_muted.swap(muted, Ordering::AcqRel);
        let result = self.send(Command::SetMuted {
            role_id: self.state.role_id(),
            muted,
        });
        if result.is_err() {
            let _ = self.state.local_muted.compare_exchange(
                muted,
                previous,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        result
    }

    pub(super) fn finish(&mut self) -> Result<(), WorkerError> {
        if !self.capture_finished {
            self.send(Command::Finish {
                attempt_id: self.attempt_id(),
            })?;
            self.capture_finished = true;
        }
        Ok(())
    }

    pub(super) fn connection(&self) -> ConnectionState {
        self.state.connection()
    }

    pub(super) fn attempt_id(&self) -> AttemptId {
        self.state.attempt_id()
    }

    pub(super) fn attempt_reached_secure(&self, attempt_id: AttemptId) -> bool {
        self.state.attempt_reached_secure(attempt_id)
    }

    pub(super) fn local_seat(&self) -> u8 {
        self.state.local_seat.load(Ordering::Acquire)
    }

    pub(super) fn peer_seat(&self) -> u8 {
        self.state.peer_seat.load(Ordering::Acquire)
    }

    pub(super) fn muted(&self) -> bool {
        self.state.local_muted.load(Ordering::Acquire)
    }

    pub(super) fn peer_muted(&self) -> bool {
        self.state.peer_muted.load(Ordering::Acquire)
    }

    pub(super) fn peer_address(&self) -> Option<SocketAddr> {
        (self.connection() == ConnectionState::SecureReady)
            .then(|| self.state.peer_address())
            .flatten()
    }

    pub(super) fn gaps(&self) -> u64 {
        self.state.gaps.load(Ordering::Relaxed)
    }

    pub(super) fn outbound_overflows(&self) -> u64 {
        self.outbound_overflows.load(Ordering::Relaxed)
    }

    pub(super) fn playout_overflows(&self) -> u64 {
        self.playout_overflows.load(Ordering::Relaxed)
    }

    pub(super) fn receive_errors(&self) -> u64 {
        self.state.receive_errors.load(Ordering::Relaxed)
    }

    pub(super) fn send_failures(&self) -> u64 {
        self.state.send_failures.load(Ordering::Relaxed)
    }

    pub(super) fn worker_error(&self) -> Option<WorkerError> {
        self.state.error()
    }

    fn current_addresses(&self) -> Result<Vec<Ipv4Addr>, DirectError> {
        self.address_source.current()
    }

    fn network_changed(&self) -> bool {
        // Having no route means the network may come back; only a different one is a change.
        let route = self.address_source.default_route();
        let route_moved = route.is_some() && route != self.default_route;
        self.state.public_changed.load(Ordering::Acquire) || route_moved
    }

    fn lacks_public_address(&self) -> bool {
        self.public.is_none() && !self.stun_servers.is_empty()
    }

    pub(super) fn local_address(&self) -> SocketAddr {
        self.local_addresses[0]
    }

    #[cfg(test)]
    fn local_addresses(&self) -> &[SocketAddr] {
        &self.local_addresses
    }

    pub(super) fn drain_events(&mut self) -> Vec<WorkerEvent> {
        collect_event_batch(std::iter::from_fn(|| self.events.try_pop()))
    }

    fn drain_diagnostics(&mut self) -> Vec<Stamped> {
        let mut diagnostics: Vec<_> = std::iter::from_fn(|| self.diagnostics.try_pop())
            .take(DIAGNOSTIC_RING_CAPACITY)
            .collect();
        let dropped = self.state.dropped_diagnostics.swap(0, Ordering::AcqRel);
        if dropped > 0 {
            diagnostics.push(Stamped::now(Diagnostic::LogDropped(dropped)));
        }
        diagnostics
    }

    fn arm_one_session(&self) -> Result<OneSessionControl, WorkerError> {
        let attempt_id = self.attempt_id();
        self.request_value(|reply| Command::ArmOneSession { attempt_id, reply })?;
        Ok(OneSessionControl(self.control()))
    }

    fn activate_role(
        &mut self,
        role: Role,
        sockets: Vec<StdUdpSocket>,
        public: Option<PublicRoute>,
        engine_start: EngineStart,
    ) -> Result<(), WorkerError> {
        let identity =
            Identity::generate().ok_or_else(|| error(WorkerErrorCategory::Configuration))?;
        let local_addresses = self.request_value(|reply| Command::ActivateRole {
            role,
            sockets,
            identity: identity.clone(),
            public,
            engine_start,
            reply,
        })?;
        self.local_addresses = local_addresses;
        self.identity = Some(identity);
        self.public = public;
        self.default_route = self.address_source.default_route();
        self.capture_finished = false;
        Ok(())
    }

    fn media(&self) -> Result<PeerMedia, DirectError> {
        let identity = self.identity.as_ref().ok_or(DirectError::Configuration)?;
        let hosts = self
            .local_addresses
            .iter()
            .filter_map(|address| match address {
                SocketAddr::V4(address) => Some(*address),
                SocketAddr::V6(_) => None,
            })
            .take(MAX_HOSTS)
            .collect();
        let public = self.public.map(|public| public.address);
        PeerMedia::new(hosts, public, identity.fingerprint())
            .map_err(|_| DirectError::Configuration)
    }

    fn await_reply_contact(
        &mut self,
        link: Capability,
        sockets: Vec<StdUdpSocket>,
        public: Option<PublicRoute>,
        lifetime: Duration,
    ) -> Result<ReplyCode, WorkerError> {
        let setup = || error(WorkerErrorCategory::Configuration);
        let nonce = Reply::fresh_nonce().map_err(|_| setup())?;
        let credentials = reply::credentials(&link, &nonce, Role::Joiner);
        self.activate_role(
            Role::Joiner,
            sockets,
            public,
            EngineStart::Held(credentials),
        )?;
        let offer = ValidatedOffer::parse(&self.create_offer()?).map_err(|_| setup())?;
        let mids = offer.mids().ok_or_else(setup)?;
        let reply = Reply::new(nonce, mids, self.media().map_err(|_| setup())?);
        let expires = Instant::now() + lifetime;
        let code = ReplyCode {
            text: reply.encode(&link),
            expires,
        };
        self.request_value(|sender| Command::AwaitContact {
            waiting: Box::new(WaitingForContact::new(&link, &reply, expires)),
            reply: sender,
        })?;
        Ok(code)
    }

    fn mint(
        &self,
        endpoints: impl IntoIterator<Item = SocketAddrV4>,
    ) -> Result<Capability, DirectError> {
        Capability::mint(endpoints, self.media()?).map_err(|_| DirectError::Configuration)
    }

    fn retire_role(&mut self) -> Result<(), WorkerError> {
        let result = self.request_value(Command::RetireRole);
        self.clear_role_state();
        result
    }

    fn retire_role_unless_secure(&mut self) -> Result<ConditionalRetire, WorkerError> {
        let (sender, receiver) = sync_channel(1);
        self.send(Command::RetireRoleUnlessSecure(sender))?;
        let retirement = receive_reply(receiver)?;
        if matches!(retirement, ConditionalRetire::Attempted(_)) {
            self.clear_role_state();
        }
        Ok(retirement)
    }

    fn clear_role_state(&mut self) {
        self.local_addresses.clear();
        self.public = None;
        self.capture_finished = false;
        while self.events.try_pop().is_some() {}
    }

    pub(super) fn replace_attempt(&mut self) -> Result<(), WorkerError> {
        let receiver = self.request(Command::ReplaceAttempt)?;
        let result = receive_reply(receiver)?;
        if result.is_ok() {
            self.capture_finished = false;
        }
        result
    }

    pub(super) fn shutdown(mut self) -> Result<(), WorkerError> {
        self.shutdown_inner()
    }

    fn send(&self, command: Command) -> Result<(), WorkerError> {
        self.commands.send(command).map_err(|_| {
            self.state
                .error()
                .unwrap_or_else(|| error(WorkerErrorCategory::Engine))
        })
    }

    fn request(
        &self,
        constructor: impl FnOnce(SyncSender<Result<(), WorkerError>>) -> Command,
    ) -> Result<Receiver<Result<(), WorkerError>>, WorkerError> {
        let (sender, receiver) = sync_channel(1);
        self.send(constructor(sender))?;
        Ok(receiver)
    }

    fn request_value<T>(
        &self,
        constructor: impl FnOnce(SyncSender<Result<T, WorkerError>>) -> Command,
    ) -> Result<T, WorkerError> {
        let (sender, receiver) = sync_channel(1);
        self.send(constructor(sender))?;
        receive_reply(receiver)?
    }

    fn request_attempt_value<T>(
        &self,
        constructor: impl FnOnce(AttemptId, SyncSender<AttemptReply<T>>) -> Command,
    ) -> Result<T, WorkerError> {
        let attempt_id = self.attempt_id();
        let (sender, receiver) = sync_channel(1);
        self.send(constructor(attempt_id, sender))?;
        let reply = receive_reply(receiver)?;
        if reply.attempt_id != attempt_id {
            return Err(error(WorkerErrorCategory::Protocol));
        }
        reply.result
    }

    fn create_offer(&self) -> Result<String, WorkerError> {
        self.request_attempt_value(|attempt_id, reply| Command::CreateOffer { attempt_id, reply })
    }

    fn accept_offer(&self, offer: String) -> Result<String, WorkerError> {
        self.request_attempt_value(|attempt_id, reply| Command::AcceptOffer {
            attempt_id,
            offer,
            reply,
        })
    }

    fn accept_answer(&self, answer: String) -> Result<(), WorkerError> {
        self.accept_answer_before(answer, None)
    }

    fn accept_answer_before(
        &self,
        answer: String,
        readiness_deadline: Option<Instant>,
    ) -> Result<(), WorkerError> {
        self.request_attempt_value(|attempt_id, reply| Command::AcceptAnswer {
            attempt_id,
            answer,
            readiness_deadline,
            reply,
        })
    }

    fn control(&self) -> WorkerControl {
        WorkerControl {
            role_id: self.state.role_id(),
            commands: self.commands.clone(),
        }
    }

    #[cfg(test)]
    fn barrier(&self) -> Result<(), WorkerError> {
        self.request_value(Command::Barrier)
    }

    #[cfg(test)]
    fn send_raw(&self, contents: Vec<u8>) -> Result<(), WorkerError> {
        self.request_value(|reply| Command::SendRaw { contents, reply })
    }

    #[cfg(test)]
    fn trigger_fatal_io(&self) -> Result<(), WorkerError> {
        self.send(Command::TriggerFatalIo)
    }

    #[cfg(test)]
    fn inject_receive_errors(&self, errno: i32, count: usize) -> Result<(), WorkerError> {
        self.send(Command::InjectReceiveErrors { errno, count })
    }

    #[cfg(test)]
    fn flood_diagnostics(&self, count: usize) -> Result<(), WorkerError> {
        self.request_value(|reply| Command::FloodDiagnostics { count, reply })
    }

    #[cfg(test)]
    fn thread_finished(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn shutdown_inner(&mut self) -> Result<(), WorkerError> {
        let Some(thread) = self.thread.take() else {
            return self.state.error().map_or(Ok(()), Err);
        };
        let attempt_error = self.state.error();
        let command_result = self
            .request(Command::Shutdown)
            .and_then(receive_reply)
            .and_then(|result| result);
        let join_result = thread.join();
        if join_result.is_err() {
            self.state.fail(error(WorkerErrorCategory::Panic));
        }
        if let Some(worker_error) = attempt_error.or_else(|| self.state.error()) {
            Err(worker_error)
        } else if self.state.connection() == ConnectionState::Closed {
            Ok(())
        } else {
            command_result
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

fn collect_event_batch(events: impl Iterator<Item = WorkerEvent>) -> Vec<WorkerEvent> {
    events.take(EVENT_RING_CAPACITY).collect()
}

#[derive(Clone)]
struct WorkerControl {
    role_id: RoleId,
    commands: UnboundedSender<Command>,
}

struct OneSessionControl(WorkerControl);

impl WorkerControl {
    fn fail(&self, worker_error: WorkerError) {
        let _ = self.commands.send(Command::ExternalFailure {
            role_id: self.role_id,
            worker_error,
        });
    }

    async fn accept_direct_offer(
        &self,
        lease: ReservationLease,
        offer: String,
    ) -> Result<DirectAttempt, RejectReason> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(Command::AcceptDirectOffer {
                role_id: self.role_id,
                lease,
                offer,
                reply,
            })
            .map_err(|_| RejectReason::LocalSetup)?;
        receiver.await.unwrap_or(Err(RejectReason::LocalSetup))
    }

    async fn attach_reservation(&self, attempt: DirectAttemptIdentity, reservation: Reservation) {
        let (reply, receiver) = oneshot::channel();
        if self
            .commands
            .send(Command::AttachReservation {
                attempt,
                reservation,
                reply,
            })
            .is_ok()
        {
            let _ = receiver.await;
        }
    }

    async fn retire(&self, attempt: DirectAttemptIdentity) {
        let (reply, receiver) = oneshot::channel();
        if self
            .commands
            .send(Command::RetireLease { attempt, reply })
            .is_ok()
        {
            let _ = receiver.await;
        }
    }
}

fn receive_reply<T>(receiver: Receiver<T>) -> Result<T, WorkerError> {
    receiver
        .recv()
        .map_err(|_| error(WorkerErrorCategory::Engine))
}

#[cfg(test)]
fn replace_attempts(left: &mut Handle, right: &mut Handle) -> Result<(), WorkerError> {
    let left_reply = left.request(Command::ReplaceAttempt)?;
    let right_reply = right.request(Command::ReplaceAttempt)?;
    receive_reply(left_reply)??;
    receive_reply(right_reply)??;
    left.capture_finished = false;
    right.capture_finished = false;
    Ok(())
}

struct AttemptReply<T> {
    attempt_id: AttemptId,
    result: Result<T, WorkerError>,
}

#[derive(Clone, Copy)]
enum ConditionalRetire {
    RefusedSecure,
    Attempted(Result<(), WorkerError>),
}

#[derive(Clone, Copy)]
struct DirectAttemptIdentity {
    lease: ReservationLease,
    attempt_id: AttemptId,
}

struct DirectAttempt {
    identity: DirectAttemptIdentity,
    answer: String,
}

#[derive(Clone, Copy)]
struct ReadyPayload {
    local_seat: u8,
    peer_seat: u8,
    peer_muted: bool,
    peer_address: SocketAddr,
}

enum Command {
    CaptureReady {
        attempt_id: AttemptId,
        count: usize,
    },
    SetMuted {
        role_id: RoleId,
        muted: bool,
    },
    ExternalFailure {
        role_id: RoleId,
        worker_error: WorkerError,
    },
    Finish {
        attempt_id: AttemptId,
    },
    CreateOffer {
        attempt_id: AttemptId,
        reply: SyncSender<AttemptReply<String>>,
    },
    AcceptOffer {
        attempt_id: AttemptId,
        offer: String,
        reply: SyncSender<AttemptReply<String>>,
    },
    AcceptAnswer {
        attempt_id: AttemptId,
        answer: String,
        readiness_deadline: Option<Instant>,
        reply: SyncSender<AttemptReply<()>>,
    },
    AcceptDirectOffer {
        role_id: RoleId,
        lease: ReservationLease,
        offer: String,
        reply: oneshot::Sender<Result<DirectAttempt, RejectReason>>,
    },
    AttachReservation {
        attempt: DirectAttemptIdentity,
        reservation: Reservation,
        reply: oneshot::Sender<()>,
    },
    RetireLease {
        attempt: DirectAttemptIdentity,
        reply: oneshot::Sender<()>,
    },
    ArmOneSession {
        attempt_id: AttemptId,
        reply: SyncSender<Result<(), WorkerError>>,
    },
    ActivateRole {
        role: Role,
        sockets: Vec<StdUdpSocket>,
        identity: Identity,
        public: Option<PublicRoute>,
        engine_start: EngineStart,
        reply: SyncSender<Result<Vec<SocketAddr>, WorkerError>>,
    },
    AcceptReply {
        role_id: RoleId,
        admission: Admission,
        timeout: Duration,
        offer: String,
        credentials: IceCreds,
        reply: SyncSender<Result<AttemptId, ReplyError>>,
    },
    AwaitContact {
        waiting: Box<WaitingForContact>,
        reply: SyncSender<Result<(), WorkerError>>,
    },
    RetireRole(SyncSender<Result<(), WorkerError>>),
    RetireRoleUnlessSecure(SyncSender<ConditionalRetire>),
    ReplaceAttempt(SyncSender<Result<(), WorkerError>>),
    #[cfg(test)]
    Barrier(SyncSender<Result<(), WorkerError>>),
    #[cfg(test)]
    SendRaw {
        contents: Vec<u8>,
        reply: SyncSender<Result<(), WorkerError>>,
    },
    #[cfg(test)]
    SendRawTo(Vec<u8>, SocketAddr),
    #[cfg(test)]
    PretendInterrupted,
    #[cfg(test)]
    TriggerFatalIo,
    #[cfg(test)]
    InvalidateAudioSender,
    #[cfg(test)]
    InjectReceiveErrors {
        errno: i32,
        count: usize,
    },
    #[cfg(test)]
    FloodDiagnostics {
        count: usize,
        reply: SyncSender<Result<(), WorkerError>>,
    },
    Shutdown(SyncSender<Result<(), WorkerError>>),
}

enum EngineStart {
    Eager,
    Dormant,
    Held(IceCreds),
}

struct WaitingForContact {
    minter: Vec<SocketAddr>,
    local: IceCreds,
    remote: IceCreds,
    answer: String,
    next_probe: Instant,
    expires: Instant,
}

impl WaitingForContact {
    fn new(link: &Capability, reply: &Reply, expires: Instant) -> Self {
        let remote = reply.credentials(link, Role::Minter);
        Self {
            minter: link.media().candidates().collect(),
            local: reply.credentials(link, Role::Joiner),
            answer: sdp::rebuild_answer(link.media(), &remote, reply.mids()),
            remote,
            next_probe: Instant::now(),
            expires,
        }
    }

    fn is_contact(&self, source: SocketAddr, contents: &[u8]) -> bool {
        self.minter.contains(&source)
            && reply::is_authenticated_contact(contents, &self.local, &self.remote)
    }
}

struct PublicRefresh {
    suspicious: bool,
    next: Instant,
    pending: Option<RequestId>,
}

fn start_role(
    input: WorkerInput,
    role: Role,
    sockets: Vec<StdUdpSocket>,
    public: Option<PublicRoute>,
    engine_start: EngineStart,
    #[cfg(test)] trace: Option<Trace>,
    #[cfg(not(test))] _trace: Option<()>,
) -> Result<Handle, WorkerError> {
    let mut worker = start_inner(
        input,
        #[cfg(test)]
        trace,
        #[cfg(not(test))]
        None,
    )?;
    if let Err(worker_error) = worker.activate_role(role, sockets, public, engine_start) {
        let _ = worker.shutdown();
        return Err(worker_error);
    }
    Ok(worker)
}

fn start_dormant_minter(
    input: WorkerInput,
    sockets: Vec<StdUdpSocket>,
    public: Option<PublicRoute>,
) -> Result<Handle, WorkerError> {
    start_role(
        input,
        Role::Minter,
        sockets,
        public,
        EngineStart::Dormant,
        None,
    )
}

#[cfg(test)]
fn start_dormant_traced(input: WorkerInput, trace: Trace) -> Result<Handle, WorkerError> {
    let sockets = bind_current(&input.local_addresses, bind_udp_for_setup)
        .value
        .map_err(|_| error(WorkerErrorCategory::Configuration))?;
    start_role(
        input,
        Role::Minter,
        sockets,
        None,
        EngineStart::Dormant,
        Some(trace),
    )
}

fn start_inner(
    input: WorkerInput,
    #[cfg(test)] trace: Option<Trace>,
    #[cfg(not(test))] _trace: Option<()>,
) -> Result<Handle, WorkerError> {
    if let LocalAddresses::Fixed(addresses) = &input.local_addresses {
        normalise_addresses(addresses)?;
    }
    let address_source = input.local_addresses.clone();
    let stun_servers = input.stun_servers.clone();
    let playout_overflows = input.playout_overflows.clone();
    let state = Arc::new(PublishedState::new());
    let one_session_occupancy = Arc::new(Mutex::new(None));
    let outbound_overflows = Arc::new(AtomicU64::new(0));
    let (capture_producer, capture_consumer) = HeapRb::<f32>::new(MIN_RING_CAPACITY).split();
    let (event_producer, event_consumer) = HeapRb::<WorkerEvent>::new(EVENT_RING_CAPACITY).split();
    let (mut diagnostic_producer, diagnostic_consumer) =
        HeapRb::<Stamped>::new(DIAGNOSTIC_RING_CAPACITY).split();
    let (command_sender, command_receiver) = unbounded_channel();
    let (startup_sender, startup_receiver) = sync_channel(1);
    let panic_state = state.clone();
    let thread_state = state.clone();
    let thread_one_session_occupancy = one_session_occupancy.clone();

    let thread = std::thread::Builder::new()
        .name("resonance-direct".to_owned())
        .stack_size(WORKER_STACK)
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                run_thread(
                    input,
                    capture_consumer,
                    command_receiver,
                    event_producer,
                    &mut diagnostic_producer,
                    thread_state,
                    thread_one_session_occupancy,
                    startup_sender,
                    #[cfg(test)]
                    trace,
                )
            }));
            let exit = result.unwrap_or_else(|_| {
                panic_state.fail(error(WorkerErrorCategory::Panic));
                WorkerExit::Panic
            });
            push_diagnostic(
                &mut diagnostic_producer,
                &panic_state,
                Diagnostic::WorkerExit(exit),
            );
        })
        .map_err(|_| error(WorkerErrorCategory::Configuration))?;

    match startup_receiver.recv() {
        Ok(Ok(())) => {}
        Ok(Err(startup_error)) => {
            let _ = thread.join();
            return Err(startup_error);
        }
        Err(_) => {
            let _ = thread.join();
            return Err(state
                .error()
                .unwrap_or_else(|| error(WorkerErrorCategory::Panic)));
        }
    }

    Ok(Handle {
        capture: capture_producer,
        commands: command_sender,
        events: event_consumer,
        diagnostics: diagnostic_consumer,
        state,
        one_session_occupancy,
        outbound_overflows,
        playout_overflows,
        address_source,
        default_route: None,
        local_addresses: Vec::new(),
        identity: None,
        public: None,
        stun_servers,
        capture_finished: false,
        thread: Some(thread),
    })
}

pub(crate) struct PreparedMinter {
    worker: Handle,
    listeners: Vec<StdTcpListener>,
    capability: Capability,
    diagnostics: Vec<Stamped>,
}

impl PreparedMinter {
    fn start(
        worker_input: WorkerInput,
        pairs: Vec<(StdUdpSocket, StdTcpListener)>,
    ) -> Result<Self, DirectError> {
        let (sockets, listeners): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
        let endpoints = listener_endpoints(&listeners)?;
        let LocalRoute {
            sockets,
            public,
            diagnostic,
            ..
        } = LocalRoute::learn(sockets, None, &worker_input.stun_servers);
        let diagnostics = diagnostic.into_iter().collect();
        let worker =
            start_dormant_minter(worker_input, sockets, public).map_err(DirectError::Worker)?;
        let capability = match worker.mint(endpoints) {
            Ok(capability) => capability,
            Err(_) => {
                let _ = worker.shutdown();
                return Err(DirectError::Configuration);
            }
        };
        Ok(Self {
            worker,
            listeners,
            capability,
            diagnostics,
        })
    }

    pub(crate) fn drain_diagnostics(&mut self) -> Vec<Stamped> {
        std::mem::take(&mut self.diagnostics)
    }

    pub(crate) fn activate(self) -> Result<DirectHandle, DirectError> {
        let Self {
            worker,
            listeners,
            capability,
            diagnostics,
        } = self;
        let signalling = SignallingThread::spawn(listeners, capability.clone(), worker.control());
        Self::finish_activation(worker, capability, diagnostics, signalling)
    }

    pub(crate) fn activate_one_session(self) -> Result<DirectHandle, DirectError> {
        let control = self.worker.arm_one_session().map_err(DirectError::Worker)?;
        let Self {
            worker,
            listeners,
            capability,
            diagnostics,
        } = self;
        let signalling =
            SignallingThread::spawn_one_session(listeners, capability.clone(), control);
        Self::finish_activation(worker, capability, diagnostics, signalling)
    }

    fn finish_activation(
        worker: Handle,
        capability: Capability,
        diagnostics: Vec<Stamped>,
        signalling: Result<SignallingThread, DirectError>,
    ) -> Result<DirectHandle, DirectError> {
        match signalling {
            Ok(signalling) => Ok(DirectHandle {
                worker: Some(worker),
                pending: None,
                strict_router: false,
                signalling: Some(signalling),
                capability: Some(capability),
                diagnostics,
            }),
            Err(error) => {
                let _ = worker.shutdown();
                Err(error)
            }
        }
    }
}

pub(crate) fn discover_ipv4_addresses() -> Result<Vec<Ipv4Addr>, DirectError> {
    let interfaces = if_addrs::get_if_addrs().map_err(|_| DirectError::Configuration)?;
    let addresses = interfaces
        .into_iter()
        .filter(|interface| interface.is_loopback() || interface.is_oper_up())
        .filter_map(|interface| match interface.addr {
            IfAddr::V4(address) if usable_interface_ipv4(&address) => Some(address.ip),
            _ => None,
        })
        .collect::<Vec<_>>();
    let addresses = rank_addresses(addresses, default_route_address());
    if addresses.is_empty() {
        Err(DirectError::Configuration)
    } else {
        Ok(addresses)
    }
}

fn default_route_address() -> Option<Ipv4Addr> {
    let socket = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // Connecting a UDP socket picks a route but sends nothing; the target is a documentation address.
    socket.connect((Ipv4Addr::new(203, 0, 113, 1), 9)).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(address) => Some(*address.ip()),
        SocketAddr::V6(_) => None,
    }
}

fn rank_addresses(mut addresses: Vec<Ipv4Addr>, default_route: Option<Ipv4Addr>) -> Vec<Ipv4Addr> {
    if addresses.iter().any(|address| !address.is_loopback()) {
        addresses.retain(|address| !address.is_loopback());
    }
    addresses.sort_unstable_by_key(|address| {
        (
            Some(*address) != default_route,
            !address.is_private(),
            *address,
        )
    });
    addresses.dedup();
    addresses.truncate(MAX_HOSTS);
    addresses
}

pub(crate) fn start_idle(input: SessionInput) -> Result<DirectHandle, DirectError> {
    let worker = start_inner(input.into_worker(), None).map_err(DirectError::Worker)?;
    Ok(DirectHandle {
        worker: Some(worker),
        pending: None,
        strict_router: false,
        signalling: None,
        capability: None,
        diagnostics: Vec::new(),
    })
}

fn listener_endpoints(
    listeners: &[StdTcpListener],
) -> Result<Vec<std::net::SocketAddrV4>, DirectError> {
    listeners
        .iter()
        .map(StdTcpListener::local_addr)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| DirectError::Configuration)?
        .into_iter()
        .map(|address| match address {
            SocketAddr::V4(address) => Ok(address),
            SocketAddr::V6(_) => Err(DirectError::Configuration),
        })
        .collect()
}

pub(crate) fn prepare_mint(
    input: SessionInput,
) -> Result<(PreparedMinter, MintedCapability), Diagnosed<DirectError>> {
    let worker_input = input.into_worker();
    let Diagnosed {
        value: pairs,
        mut diagnostics,
    } = bind_current(&worker_input.local_addresses, bind_socket_pairs);
    let mut prepared = match pairs.and_then(|pairs| PreparedMinter::start(worker_input, pairs)) {
        Ok(prepared) => prepared,
        Err(value) => return Err(Diagnosed { value, diagnostics }),
    };
    diagnostics.append(&mut prepared.diagnostics);
    diagnostics.push(Stamped::now(Diagnostic::LinkEndpoints(
        prepared.capability.endpoints().to_vec(),
    )));
    prepared.diagnostics = diagnostics;
    let minted = MintedCapability {
        capability: prepared.capability.clone(),
    };
    Ok((prepared, minted))
}

pub(crate) fn prepare_mint_loopback(
    input: SessionInput,
) -> Result<(PreparedMinter, MintedCapability), DirectError> {
    prepare_mint(input).map_err(|error| error.value)
}

pub(crate) fn mint_loopback(
    input: SessionInput,
) -> Result<(DirectHandle, MintedCapability), DirectError> {
    let (prepared, minted) = prepare_mint_loopback(input)?;
    Ok((prepared.activate()?, minted))
}

pub(crate) enum Activation {
    Minted(Result<MintedCapability, DirectError>),
    Joined {
        result: Result<(), JoinError>,
        route_absent: bool,
    },
    Replied(Result<ReplyCode, JoinError>),
}

enum Pending {
    Mint {
        lookup: RouteLookup,
        listeners: Vec<StdTcpListener>,
    },
    Join {
        dial: Dial,
        link: Capability,
    },
    Reply {
        lookup: RouteLookup,
        link: Capability,
        lifetime: Duration,
    },
}

impl Pending {
    fn is_ready(&self) -> bool {
        match self {
            Self::Mint { lookup, .. } | Self::Reply { lookup, .. } => lookup.thread.is_finished(),
            Self::Join { dial, .. } => dial.thread.is_finished(),
        }
    }
}

struct LocalRoute {
    sockets: Vec<StdUdpSocket>,
    default_route: Option<Ipv4Addr>,
    public: Option<PublicRoute>,
    differs_by_server: bool,
    diagnostic: Option<Stamped>,
}

impl LocalRoute {
    fn learn(
        sockets: Vec<StdUdpSocket>,
        default_route: Option<Ipv4Addr>,
        servers: &[String],
    ) -> Self {
        let socket = sockets.first().filter(|_| !servers.is_empty());
        let observed = socket.map(|socket| stun::observe(socket, servers).unwrap_or_default());
        let diagnostic = observed.as_ref().map(|observed| {
            Stamped::now(Diagnostic::PublicAddress {
                address: observed.public,
                differs_by_server: observed.differs_by_server,
            })
        });
        let observed = observed.unwrap_or_default();
        Self {
            sockets,
            default_route,
            public: observed
                .server
                .zip(observed.public)
                .map(|(server, address)| PublicRoute { server, address }),
            differs_by_server: observed.differs_by_server,
            diagnostic,
        }
    }
}

struct RouteLookup {
    thread: JoinHandle<LocalRoute>,
}

impl RouteLookup {
    fn start(
        sockets: Vec<StdUdpSocket>,
        default_route: Option<Ipv4Addr>,
        servers: &[String],
    ) -> Self {
        let servers = servers.to_vec();
        Self {
            thread: std::thread::spawn(move || LocalRoute::learn(sockets, default_route, &servers)),
        }
    }

    fn finish(self) -> Option<LocalRoute> {
        self.thread.join().ok()
    }
}

struct Dial {
    thread: JoinHandle<Diagnosed<Result<JoinOutcome, JoinError>>>,
    _cancel: oneshot::Sender<()>,
}

impl Dial {
    fn start(worker: &Handle, bootstrap: BootstrapJoiner) -> Result<Self, JoinError> {
        let offer = worker.create_offer().map_err(|_| JoinError::Setup)?;
        let (cancel, cancelled) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("resonance-direct-join".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build();
                let Ok(runtime) = runtime else {
                    return Err(JoinError::Setup).into();
                };
                runtime.block_on(async {
                    tokio::select! {
                        Diagnosed { value, diagnostics } = bootstrap.offer(offer) => Diagnosed {
                            value: value.map_err(map_bootstrap_error),
                            diagnostics,
                        },
                        _ = cancelled => Err(JoinError::Setup).into(),
                    }
                })
            })
            .map_err(|_| JoinError::Setup)?;
        Ok(Self {
            thread,
            _cancel: cancel,
        })
    }

    fn finish(self) -> Diagnosed<Result<JoinOutcome, JoinError>> {
        self.thread
            .join()
            .unwrap_or_else(|_| Err(JoinError::Setup).into())
    }
}

fn bind_current<T>(
    source: &LocalAddresses,
    bind: fn(&[Ipv4Addr]) -> Diagnosed<Result<T, DirectError>>,
) -> Diagnosed<Result<T, DirectError>> {
    match source.current() {
        Ok(addresses) => bind(&addresses),
        Err(error) => Err(error).into(),
    }
}

fn bind_udp_for_setup(addresses: &[Ipv4Addr]) -> Diagnosed<Result<Vec<StdUdpSocket>, DirectError>> {
    let Diagnosed { value, diagnostics } = bind_udp_sockets(addresses);
    Diagnosed {
        value: value.map_err(DirectError::Worker),
        diagnostics,
    }
}

pub(crate) fn join_file(
    input: SessionInput,
    path: &Path,
) -> Result<DirectHandle, Diagnosed<JoinError>> {
    join(input, &read_link(path)?)
}

pub(crate) fn join_file_or_reply(
    input: SessionInput,
    path: &Path,
) -> Result<(DirectHandle, Option<ReplyCode>), Diagnosed<JoinError>> {
    let uri = read_link(path)?;
    let mut handle = start_idle(input).map_err(|_| JoinError::Setup)?;
    let result = handle
        .begin_joiner(&uri)
        .and_then(|()| match handle.wait_for_activation() {
            Some(Activation::Joined {
                route_absent: true, ..
            }) => handle.create_reply(&uri).map(Some),
            Some(Activation::Joined { result, .. }) => result.map(|()| None),
            _ => Err(JoinError::Setup),
        });
    match result {
        Ok(code) => Ok((handle, code)),
        Err(value) => Err(Diagnosed {
            value,
            diagnostics: handle.shutdown().diagnostics,
        }),
    }
}

fn direct_route_absent(diagnostics: &[Stamped]) -> bool {
    let outcome = |wanted: fn(&Diagnostic) -> bool| {
        diagnostics
            .iter()
            .any(|stamped| wanted(&stamped.diagnostic))
    };
    outcome(|diagnostic| {
        matches!(
            diagnostic,
            Diagnostic::BootstrapResult(
                BootstrapResult::Unreachable | BootstrapResult::TimedOut | BootstrapResult::Failed
            )
        )
    }) && !outcome(|diagnostic| {
        matches!(
            diagnostic,
            Diagnostic::JoinEndpoint {
                outcome: EndpointOutcome::FailedAfterReady(_),
                ..
            }
        )
    })
}

fn read_link(path: &Path) -> Result<String, JoinError> {
    File::open(path)
        .ok()
        .and_then(|file| read_bounded(&file, MAX_URI_LEN))
        .ok_or(JoinError::InvalidCapability)
}

pub(crate) fn read_reply(path: &Path) -> Option<(String, SystemTime)> {
    let file = File::open(path).ok()?;
    let modified = || file.metadata().and_then(|file| file.modified()).ok();
    let before = modified()?;
    let code = read_bounded(&file, MAX_REPLY_LEN)?;
    (modified()? == before).then_some((code, before))
}

fn read_bounded(file: &File, limit: usize) -> Option<String> {
    let mut code = String::new();
    file.take(limit as u64 + 1).read_to_string(&mut code).ok()?;
    (code.len() <= limit).then_some(code)
}

pub(crate) fn join_loopback_file(
    input: SessionInput,
    path: &Path,
) -> Result<DirectHandle, JoinError> {
    join_file(input, path).map_err(|error| error.value)
}

pub(crate) fn join(input: SessionInput, uri: &str) -> Result<DirectHandle, Diagnosed<JoinError>> {
    let mut handle = start_idle(input).map_err(|_| JoinError::Setup)?;
    match handle.activate_joiner(uri) {
        Ok(()) => Ok(handle),
        Err(value) => Err(Diagnosed {
            value,
            diagnostics: handle.shutdown().diagnostics,
        }),
    }
}

pub(crate) fn join_loopback(input: SessionInput, uri: &str) -> Result<DirectHandle, JoinError> {
    join(input, uri).map_err(|error| error.value)
}

#[cfg(test)]
fn bootstrap_and_apply_answer(
    worker: &Handle,
    capability: Capability,
) -> Diagnosed<Result<(), JoinError>> {
    bootstrap_and_apply_answer_with(worker, BootstrapJoiner::new(capability))
}

#[cfg(test)]
fn bootstrap_and_apply_answer_with(
    worker: &Handle,
    bootstrap: BootstrapJoiner,
) -> Diagnosed<Result<(), JoinError>> {
    let expected = *bootstrap.capability().media().fingerprint();
    let Diagnosed { value, diagnostics } = match Dial::start(worker, bootstrap) {
        Ok(dial) => dial.finish(),
        Err(join_error) => Err(join_error).into(),
    };
    Diagnosed {
        value: value.and_then(|outcome| apply_join_outcome(worker, outcome, &expected)),
        diagnostics,
    }
}

fn apply_join_outcome(
    worker: &Handle,
    outcome: JoinOutcome,
    expected: &[u8; FINGERPRINT_LEN],
) -> Result<(), JoinError> {
    let answer = match outcome {
        JoinOutcome::Answer(answer) => answer,
        JoinOutcome::Busy => return Err(JoinError::Busy),
        JoinOutcome::Full => return Err(JoinError::Full),
        JoinOutcome::Rejected(reason) => return Err(JoinError::Rejected(reason)),
    };
    let (answer, readiness_deadline) = answer.into_parts();
    let validated =
        ValidatedAnswer::parse(&answer).map_err(|error| JoinError::Rejected(reject_sdp(error)))?;
    if !validated.is_from(expected) {
        return Err(JoinError::UnexpectedPeer);
    }
    worker
        .accept_answer_before(answer, Some(readiness_deadline))
        .map_err(|error| match error.category {
            WorkerErrorCategory::Timeout => JoinError::TimedOut,
            _ => JoinError::Setup,
        })
}

fn map_bootstrap_error(error: BootstrapError) -> JoinError {
    match error {
        BootstrapError::Connect => JoinError::Unreachable,
        BootstrapError::Timeout => JoinError::TimedOut,
        _ => JoinError::Setup,
    }
}

struct SignallingThread {
    admission: Admission,
    cancel: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<Result<(), WorkerError>>>,
    #[cfg(test)]
    failures: UnboundedSender<SignallingTestFailure>,
}

#[derive(Clone, Copy)]
enum SignallingTestFailure {
    Accept,
    TaskPanic,
    ThreadPanic,
}

impl SignallingThread {
    fn spawn(
        listeners: Vec<StdTcpListener>,
        capability: Capability,
        control: WorkerControl,
    ) -> Result<Self, DirectError> {
        Self::spawn_inner(listeners, capability, control)
    }

    fn spawn_one_session(
        listeners: Vec<StdTcpListener>,
        capability: Capability,
        control: OneSessionControl,
    ) -> Result<Self, DirectError> {
        Self::spawn_inner(listeners, capability, control.0)
    }

    fn spawn_inner(
        listeners: Vec<StdTcpListener>,
        capability: Capability,
        control: WorkerControl,
    ) -> Result<Self, DirectError> {
        let admission = Admission::new();
        let thread_admission = admission.clone();
        let (cancel, cancelled) = oneshot::channel();
        let (startup, started) = sync_channel(1);
        let (failures, failure_receiver) = unbounded_channel();
        #[cfg(not(test))]
        let _ = failures;
        let panic_control = control.clone();
        let thread = std::thread::Builder::new()
            .name("resonance-direct-signalling".to_owned())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_io()
                        .enable_time()
                        .build()
                    else {
                        let _ = startup.send(Err(DirectError::Configuration));
                        return Ok(());
                    };
                    runtime.block_on(async move {
                        let listeners = listeners
                            .into_iter()
                            .map(TcpListener::from_std)
                            .collect::<Result<Vec<_>, _>>();
                        let Ok(listeners) = listeners else {
                            let _ = startup.send(Err(DirectError::Configuration));
                            return Ok(());
                        };
                        if listeners.is_empty() || startup.send(Ok(())).is_err() {
                            return Ok(());
                        }
                        let result = run_signalling(
                            listeners,
                            capability,
                            thread_admission,
                            control.clone(),
                            cancelled,
                            failure_receiver,
                        )
                        .await;
                        if let Err(worker_error) = result {
                            control.fail(worker_error);
                        }
                        result
                    })
                }));
                match result {
                    Ok(result) => result,
                    Err(_) => {
                        let worker_error = error(WorkerErrorCategory::Panic);
                        panic_control.fail(worker_error);
                        Err(worker_error)
                    }
                }
            })
            .map_err(|_| DirectError::Configuration)?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                admission,
                cancel: Some(cancel),
                thread: Some(thread),
                #[cfg(test)]
                failures,
            }),
            _ => {
                let _ = thread.join();
                Err(DirectError::Configuration)
            }
        }
    }

    #[cfg(test)]
    fn inject(&self, failure: SignallingTestFailure) {
        self.failures.send(failure).unwrap();
    }

    fn shutdown(mut self) -> Result<(), WorkerError> {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.thread.take().map_or(Ok(()), |thread| {
            thread
                .join()
                .unwrap_or_else(|_| Err(error(WorkerErrorCategory::Panic)))
        })
    }
}

async fn run_signalling(
    listeners: Vec<TcpListener>,
    capability: Capability,
    admission: Admission,
    control: WorkerControl,
    mut cancelled: oneshot::Receiver<()>,
    mut failures: UnboundedReceiver<SignallingTestFailure>,
) -> Result<(), WorkerError> {
    let connection_limit = ConnectionLimit::new();
    let servers = listeners
        .into_iter()
        .map(|listener| {
            Arc::new(BootstrapServer::with_connection_limit(
                listener,
                capability.clone(),
                admission.clone(),
                connection_limit.clone(),
            ))
        })
        .collect::<Vec<_>>();
    let mut tasks = JoinSet::new();
    let result = loop {
        tokio::select! {
            _ = &mut cancelled => break Ok(()),
            accepted = accept_any(&servers) => match accepted {
                Ok(Accepted::Connection(connection)) => {
                    let control = control.clone();
                    tasks.spawn(async move { run_minter_connection(*connection, control).await });
                }
                Ok(Accepted::Capacity) => {}
                Err(_) => break Err(error(WorkerErrorCategory::Signalling)),
            },
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if result.is_err_and(|join_error| join_error.is_panic()) {
                    break Err(error(WorkerErrorCategory::Panic));
                }
            },
            Some(failure) = failures.recv() => match failure {
                SignallingTestFailure::Accept => {
                    break Err(error(WorkerErrorCategory::Signalling));
                }
                SignallingTestFailure::TaskPanic => {
                    tasks.spawn(async { panic!("injected signalling task panic") });
                }
                SignallingTestFailure::ThreadPanic => {
                    panic!("injected signalling thread panic");
                }
            },
        }
    };
    tasks.abort_all();
    let mut task_panicked = false;
    while let Some(result) = tasks.join_next().await {
        task_panicked |= result.is_err_and(|join_error| join_error.is_panic());
    }
    if task_panicked {
        Err(error(WorkerErrorCategory::Panic))
    } else {
        result
    }
}

async fn accept_any(servers: &[Arc<BootstrapServer>]) -> Result<Accepted, super::bootstrap::Error> {
    let mut accepts = FuturesUnordered::new();
    for server in servers {
        accepts.push(server.accept());
    }
    accepts
        .next()
        .await
        .expect("signalling has at least one listener")
}

async fn run_minter_connection(
    connection: super::bootstrap::AcceptedConnection,
    control: WorkerControl,
) {
    let attempt = Arc::new(Mutex::new(None));
    let captured = attempt.clone();
    let handler_control = control.clone();
    let outcome = connection
        .handle(|offer, lease| async move {
            let direct = handler_control.accept_direct_offer(lease, offer).await?;
            *captured.lock().unwrap_or_else(|error| error.into_inner()) = Some(direct.identity);
            Ok(direct.answer)
        })
        .await;
    let attempt = attempt
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    match (outcome, attempt) {
        (Ok(MinterOutcome::Answered(reservation)), Some(attempt)) => {
            control.attach_reservation(attempt, reservation).await;
        }
        (_, Some(attempt)) => control.retire(attempt).await,
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn run_thread(
    input: WorkerInput,
    capture: HeapCons<f32>,
    commands: UnboundedReceiver<Command>,
    events: HeapProd<WorkerEvent>,
    diagnostics: &mut HeapProd<Stamped>,
    state: Arc<PublishedState>,
    one_session_occupancy: Arc<Mutex<Option<Occupancy>>>,
    startup: SyncSender<Result<(), WorkerError>>,
    #[cfg(test)] trace: Option<Trace>,
) -> WorkerExit {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            let startup_error = error(WorkerErrorCategory::Configuration);
            state.fail(startup_error);
            let _ = startup.send(Err(startup_error));
            return WorkerExit::Error(startup_error);
        }
    };

    runtime.block_on(async move {
        let mut core = match Core::new(
            input,
            capture,
            commands,
            events,
            diagnostics,
            state.clone(),
            one_session_occupancy,
            #[cfg(test)]
            trace,
        )
        .await
        {
            Ok(core) => core,
            Err(startup_error) => {
                state.fail(startup_error);
                let _ = startup.send(Err(startup_error));
                return WorkerExit::Error(startup_error);
            }
        };
        if startup.send(Ok(())).is_err() {
            let _ = core.close().await;
            return WorkerExit::Shutdown;
        }
        match core.run().await {
            Ok(()) => WorkerExit::Shutdown,
            Err(worker_error) => {
                core.publish_failure(worker_error);
                let _ = core.close().await;
                WorkerExit::Error(worker_error)
            }
        }
    })
}

fn push_diagnostic(
    diagnostics: &mut HeapProd<Stamped>,
    state: &PublishedState,
    diagnostic: Diagnostic,
) {
    if diagnostics.try_push(Stamped::now(diagnostic)).is_err() {
        state.dropped_diagnostics.fetch_add(1, Ordering::Relaxed);
    }
}

struct Core<'a> {
    sockets: Vec<UdpSocket>,
    local_addresses: Vec<SocketAddr>,
    remote_candidates: Vec<SocketAddr>,
    attempt_id: AttemptId,
    role_id: RoleId,
    role: Option<Role>,
    role_generation_started: bool,
    capture_rate: u32,
    capture: HeapCons<f32>,
    commands: UnboundedReceiver<Command>,
    events: HeapProd<WorkerEvent>,
    diagnostics: &'a mut HeapProd<Stamped>,
    seen_receive_errors: Vec<(AttemptId, Option<i32>, SocketAddr)>,
    seen_send_failures: Vec<(AttemptId, Option<i32>, SocketAddr, SocketAddr)>,
    state: Arc<PublishedState>,
    identity: Option<Identity>,
    public: Option<PublicRoute>,
    refresh: PublicRefresh,
    waiting: Option<Box<WaitingForContact>>,
    reply_attempt: bool,
    interrupted: bool,
    engine: Option<Box<Engine>>,
    inbound: Option<InboundRenderer>,
    lease: Option<ReservationLease>,
    readiness_deadline: Option<Instant>,
    reservation: Option<Reservation>,
    occupancy: Option<Occupancy>,
    one_session_occupancy: Arc<Mutex<Option<Occupancy>>>,
    pending_ready: Option<ReadyPayload>,
    relisten: bool,
    one_session: bool,
    closing: bool,
    #[cfg(test)]
    trace: Option<Trace>,
    #[cfg(test)]
    injected_receive_errors: std::collections::VecDeque<i32>,
}

impl<'a> Core<'a> {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        input: WorkerInput,
        capture: HeapCons<f32>,
        commands: UnboundedReceiver<Command>,
        events: HeapProd<WorkerEvent>,
        diagnostics: &'a mut HeapProd<Stamped>,
        state: Arc<PublishedState>,
        one_session_occupancy: Arc<Mutex<Option<Occupancy>>>,
        #[cfg(test)] trace: Option<Trace>,
    ) -> Result<Self, WorkerError> {
        let inbound = InboundRenderer::new(InboundInput {
            output_rate: input.output_rate,
            brirs: input.brirs,
            playout: input.playout,
            reset: input.reset,
            overflows: input.playout_overflows,
        });
        let core = Self {
            sockets: Vec::new(),
            local_addresses: Vec::new(),
            remote_candidates: Vec::new(),
            attempt_id: u64::MAX,
            role_id: u64::MAX,
            role: None,
            role_generation_started: false,
            capture_rate: input.capture_rate,
            capture,
            commands,
            events,
            diagnostics,
            seen_receive_errors: Vec::new(),
            seen_send_failures: Vec::new(),
            state,
            identity: None,
            public: None,
            refresh: PublicRefresh {
                suspicious: false,
                next: Instant::now(),
                pending: None,
            },
            waiting: None,
            reply_attempt: false,
            interrupted: false,
            engine: None,
            inbound: Some(inbound),
            lease: None,
            readiness_deadline: None,
            reservation: None,
            occupancy: None,
            one_session_occupancy,
            pending_ready: None,
            relisten: false,
            one_session: false,
            closing: false,
            #[cfg(test)]
            trace,
            #[cfg(test)]
            injected_receive_errors: std::collections::VecDeque::new(),
        };
        Ok(core)
    }

    async fn activate_role(
        &mut self,
        role: Role,
        sockets: Vec<StdUdpSocket>,
        identity: Identity,
        public: Option<PublicRoute>,
        engine_start: EngineStart,
    ) -> Result<Vec<SocketAddr>, WorkerError> {
        if self.role.is_some() || sockets.is_empty() || sockets.len() > MAX_HOSTS {
            return Err(error(WorkerErrorCategory::Configuration));
        }
        let sockets = sockets
            .into_iter()
            .map(UdpSocket::from_std)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| error(WorkerErrorCategory::Configuration))?;
        let local_addresses = sockets
            .iter()
            .map(UdpSocket::local_addr)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| error(WorkerErrorCategory::Configuration))?;
        self.begin_role_generation()?;
        self.role = Some(role);
        self.identity = Some(identity);
        self.public = public;
        self.state.public_changed.store(false, Ordering::Release);
        self.refresh.next = Instant::now() + PUBLIC_REFRESH;
        self.refresh.suspicious = false;
        self.sockets = sockets;
        self.local_addresses = local_addresses;
        self.relisten = matches!(engine_start, EngineStart::Dormant);
        self.closing = false;
        self.state
            .reset_role(self.attempt_id, self.role_id, self.role);

        let credentials = match engine_start {
            EngineStart::Eager => Some(None),
            EngineStart::Held(credentials) => Some(Some(credentials)),
            EngineStart::Dormant => None,
        };
        if let Some(reply_credentials) = credentials {
            self.reply_attempt = reply_credentials.is_some();
            let inbound = self
                .inbound
                .take()
                .ok_or_else(|| error(WorkerErrorCategory::Engine))?;
            let mut engine = match Engine::new_recoverable(
                Instant::now(),
                role,
                self.engine_options(reply_credentials),
                self.capture_rate,
                inbound,
            ) {
                Ok(engine) => engine,
                Err((_, inbound)) => {
                    self.inbound = Some(*inbound);
                    let _ = self.retire_role().await;
                    return Err(error(WorkerErrorCategory::Engine));
                }
            };
            if engine
                .set_muted(self.state.local_muted.load(Ordering::Acquire))
                .is_err()
            {
                self.inbound = Some(engine.into_inbound());
                let _ = self.retire_role().await;
                return Err(error(WorkerErrorCategory::Engine));
            }
            self.engine = Some(Box::new(engine));
            let mut added = self.add_local_candidates().await;
            if added.is_ok() && self.reply_attempt {
                added = self.add_public_candidate();
            }
            if let Err(worker_error) = added {
                let _ = self.retire_role().await;
                return Err(worker_error);
            }
        }
        Ok(self.local_addresses.clone())
    }

    fn engine_options(&self, reply_credentials: Option<IceCreds>) -> EngineOptions {
        EngineOptions {
            identity: self.identity.clone(),
            reply_credentials,
        }
    }

    fn add_public_candidate(&mut self) -> Result<(), WorkerError> {
        let Some(public) = self.public else {
            return Ok(());
        };
        let base = self.local_addresses[0];
        self.engine_mut()?
            .add_public_candidate(public.address.into(), base)
            .map_err(|_| error(WorkerErrorCategory::Engine))
    }

    fn end_reply_attempt(&mut self) {
        self.waiting = None;
        self.reply_attempt = false;
        self.interrupted = false;
    }

    async fn retire_role(&mut self) -> Result<(), WorkerError> {
        self.state.invalidate_capture();
        if self.role.is_none() {
            return Ok(());
        }
        let mut result = Ok(());
        if let Some(mut old) = self.engine.take() {
            let _ = old.close();
            let transmits = old.take_transmits();
            if !self.remote_candidates.is_empty() {
                result = self.send_transmits(transmits).await;
            }
            self.inbound = Some((*old).into_inbound());
        }
        if let Some(inbound) = self.inbound.as_mut() {
            inbound.reset_for_attempt(None);
        }
        self.end_reply_attempt();
        self.public = None;
        self.sockets.clear();
        self.local_addresses.clear();
        self.remote_candidates.clear();
        self.lease = None;
        self.readiness_deadline = None;
        self.reservation = None;
        self.occupancy = None;
        *self
            .one_session_occupancy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.pending_ready = None;
        self.relisten = false;
        self.one_session = false;
        self.closing = false;
        self.role = None;
        let generation_result = self.advance_attempt().and_then(|()| self.advance_role());
        self.state.reset_role(self.attempt_id, self.role_id, None);
        result.and(generation_result)
    }

    fn begin_role_generation(&mut self) -> Result<(), WorkerError> {
        if self.role_generation_started {
            self.advance_attempt()?;
            self.advance_role()?;
        } else {
            self.attempt_id = 0;
            self.role_id = 0;
            self.role_generation_started = true;
        }
        Ok(())
    }

    fn advance_attempt(&mut self) -> Result<(), WorkerError> {
        let attempt_id = self
            .attempt_id
            .checked_add(1)
            .filter(|attempt_id| *attempt_id != CAPTURE_DROPPED)
            .ok_or_else(|| error(WorkerErrorCategory::Configuration))?;
        self.attempt_id = attempt_id;
        Ok(())
    }

    fn advance_role(&mut self) -> Result<(), WorkerError> {
        self.role_id = self
            .role_id
            .checked_add(1)
            .ok_or_else(|| error(WorkerErrorCategory::Configuration))?;
        Ok(())
    }

    async fn run(&mut self) -> Result<(), WorkerError> {
        let mut receive_buffer = vec![0; RECEIVE_BUFFER_LEN];
        let mut receive_cursor = 0;
        loop {
            let wake = if let Some(wake) = self.injected_receive_error() {
                wake
            } else {
                let deadline = self.next_deadline();
                if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                    let result = self.handle_deadline().await;
                    if !self.apply_attempt_result(result).await? {
                        return Ok(());
                    }
                    continue;
                }
                tokio::select! {
                    command = self.commands.recv() => Wake::Command(command),
                    received = receive_from_any(
                        &self.sockets,
                        &mut receive_buffer,
                        &mut receive_cursor,
                    ) => Wake::Datagram(received),
                    () = sleep_until_some(deadline) => Wake::Timeout,
                }
            };

            let result = match wake {
                Wake::Command(Some(command)) => self.handle_command(command).await,
                Wake::Command(None) => {
                    self.close().await?;
                    return Ok(());
                }
                Wake::Datagram((socket_index, Ok((len, source)))) => {
                    let contents = &receive_buffer[..len];
                    if self.observe_public_address(source, contents) || !self.is_active() {
                        Ok(true)
                    } else {
                        let destination = self.local_addresses[socket_index];
                        self.handle_datagram(source, destination, contents).await
                    }
                }
                Wake::Datagram((socket_index, Err(io_error))) => {
                    let ignored = is_candidate_route_error(&io_error);
                    self.record_receive_error(socket_index, &io_error, ignored);
                    if !ignored {
                        return Err(io_failure(&io_error));
                    }
                    Ok(true)
                }
                Wake::Timeout => self.handle_deadline().await,
            };
            if !self.apply_attempt_result(result).await? {
                return Ok(());
            }
        }
    }

    fn is_active(&self) -> bool {
        self.engine.is_some()
            && !matches!(
                self.state.connection(),
                ConnectionState::Closed | ConnectionState::Failed
            )
    }

    fn next_deadline(&self) -> Option<Instant> {
        let active = self.is_active();
        let engine = self
            .engine
            .as_ref()
            .filter(|_| active)
            .and_then(|engine| engine.next_timeout());
        let lease = self
            .lease
            .filter(|_| active)
            .map(ReservationLease::deadline);
        let readiness = self.readiness_deadline.filter(|_| active);
        [engine, lease, readiness, self.next_upkeep()]
            .into_iter()
            .flatten()
            .min()
    }

    async fn handle_deadline(&mut self) -> Result<bool, WorkerError> {
        if self.reservation_expired() {
            return self.retire_to_dormant().await.map(|()| true);
        }
        if self.readiness_expired() {
            return self.expire_readiness().await.map(|()| true);
        }
        let now = Instant::now();
        if self.next_upkeep().is_some_and(|next| next <= now) {
            self.upkeep(now).await?;
        }
        let engine_due = self
            .engine
            .as_ref()
            .filter(|_| self.is_active())
            .and_then(|engine| engine.next_timeout())
            .is_some_and(|next| next <= now);
        if engine_due {
            self.handle_timeout().await
        } else {
            Ok(true)
        }
    }

    fn keeps_mapping_open(&self) -> bool {
        self.public.is_some()
            && match self.role {
                Some(Role::Minter) => self.engine.is_none() || self.interrupted,
                Some(Role::Joiner) => self.waiting.is_some() || self.interrupted,
                None => false,
            }
    }

    fn next_upkeep(&self) -> Option<Instant> {
        let refresh = self.keeps_mapping_open().then_some(self.refresh.next);
        let waiting = self
            .waiting
            .as_ref()
            .map(|waiting| waiting.next_probe.min(waiting.expires));
        [refresh, waiting].into_iter().flatten().min()
    }

    async fn upkeep(&mut self, now: Instant) -> Result<(), WorkerError> {
        if self
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.expires <= now)
        {
            return Err(error(WorkerErrorCategory::Timeout));
        }
        if let Some(waiting) = self
            .waiting
            .as_mut()
            .filter(|waiting| waiting.next_probe <= now)
        {
            waiting.next_probe = now + PROBE_INTERVAL;
            let minter = waiting.minter.clone();
            for address in minter {
                self.send_upkeep(address).await?;
            }
        }
        if self.keeps_mapping_open()
            && self.refresh.next <= now
            && let Some(public) = self.public
        {
            self.refresh.next = now + PUBLIC_REFRESH;
            self.refresh.pending = self.send_upkeep(public.server).await?;
        }
        Ok(())
    }

    async fn send_upkeep(&self, destination: SocketAddr) -> Result<Option<RequestId>, WorkerError> {
        let id = RequestId::fresh().map_err(|_| error(WorkerErrorCategory::Configuration))?;
        let sent = match self.sockets.first() {
            Some(socket) => socket.send_to(&id.request(), destination).await.is_ok(),
            None => false,
        };
        Ok(sent.then_some(id))
    }

    fn observe_public_address(&mut self, source: SocketAddr, contents: &[u8]) -> bool {
        let Some(public) = self.public.filter(|public| public.server == source) else {
            return false;
        };
        let observed = self
            .refresh
            .pending
            .and_then(|pending| pending.mapped_address(contents));
        if let Some(address) = observed {
            self.refresh.pending = None;
            let differs = address != public.address;
            let confirmed = differs && self.refresh.suspicious;
            if differs && !confirmed {
                self.refresh.next = Instant::now() + PUBLIC_RECHECK.min(PUBLIC_REFRESH);
            }
            self.refresh.suspicious = differs;
            let reported = self.state.public_changed.swap(confirmed, Ordering::AcqRel);
            if confirmed && !reported {
                self.diagnose(Diagnostic::PublicAddressChanged(address));
            }
        }
        true
    }

    fn diagnose_reply_failure(&mut self) {
        if self.reply_attempt
            && self.role == Some(Role::Minter)
            && self.state.connection() == ConnectionState::Waiting
        {
            self.diagnose(Diagnostic::ReplyFailed {
                attempt: self.attempt_id,
            });
        }
    }

    #[cfg(test)]
    fn injected_receive_error(&mut self) -> Option<Wake> {
        if self.sockets.is_empty() {
            return None;
        }
        let errno = self.injected_receive_errors.pop_front()?;
        Some(Wake::Datagram((
            0,
            Err(io::Error::from_raw_os_error(errno)),
        )))
    }

    #[cfg(not(test))]
    fn injected_receive_error(&mut self) -> Option<Wake> {
        None
    }

    fn reservation_expired(&self) -> bool {
        self.lease
            .is_some_and(|lease| lease.deadline() <= Instant::now())
    }

    fn readiness_expired(&self) -> bool {
        self.readiness_deadline
            .is_some_and(|deadline| deadline <= Instant::now())
    }

    async fn expire_readiness(&mut self) -> Result<(), WorkerError> {
        if self.role == Some(Role::Minter) {
            self.retire_to_dormant().await
        } else {
            Err(error(WorkerErrorCategory::Timeout))
        }
    }

    async fn apply_attempt_result(
        &mut self,
        result: Result<bool, WorkerError>,
    ) -> Result<bool, WorkerError> {
        match result {
            Ok(keep_running) => Ok(keep_running),
            Err(worker_error) if worker_error.category == WorkerErrorCategory::Io => {
                Err(worker_error)
            }
            Err(worker_error)
                if self.reply_attempt
                    && self.role == Some(Role::Minter)
                    && self.state.connection() == ConnectionState::Waiting =>
            {
                self.diagnose(Diagnostic::AttemptFailed {
                    attempt: self.attempt_id,
                    error: worker_error,
                });
                self.retire_to_dormant().await?;
                Ok(true)
            }
            Err(worker_error) => {
                self.publish_failure(worker_error);
                Ok(true)
            }
        }
    }

    async fn handle_command(&mut self, command: Command) -> Result<bool, WorkerError> {
        match command {
            Command::ActivateRole {
                role,
                sockets,
                identity,
                public,
                engine_start,
                reply,
            } => {
                let result = self
                    .activate_role(role, sockets, identity, public, engine_start)
                    .await;
                let _ = reply.send(result);
                Ok(true)
            }
            Command::RetireRole(reply) => {
                let result = self.retire_role().await;
                let _ = reply.send(result);
                Ok(true)
            }
            Command::RetireRoleUnlessSecure(reply) => {
                let result = if self.state.connection() == ConnectionState::SecureReady
                    && !self.interrupted
                {
                    ConditionalRetire::RefusedSecure
                } else {
                    ConditionalRetire::Attempted(self.retire_role().await)
                };
                let _ = reply.send(result);
                Ok(true)
            }
            Command::Shutdown(reply) => {
                let result = self.close().await;
                let _ = reply.send(result);
                Ok(false)
            }
            Command::SetMuted { role_id, muted } => self.set_muted(role_id, muted).await,
            #[cfg(test)]
            Command::PretendInterrupted => {
                self.interrupted = true;
                self.state.interrupted.store(true, Ordering::Release);
                Ok(true)
            }
            #[cfg(test)]
            Command::SendRawTo(contents, destination) => {
                let _ = self.sockets[0].send_to(&contents, destination).await;
                Ok(true)
            }
            #[cfg(test)]
            Command::InjectReceiveErrors { errno, count } => {
                self.injected_receive_errors
                    .extend(std::iter::repeat_n(errno, count));
                Ok(true)
            }
            #[cfg(test)]
            Command::FloodDiagnostics { count, reply } => {
                for _ in 0..count {
                    self.diagnose(Diagnostic::DtlsConnected {
                        attempt: self.attempt_id,
                    });
                }
                let _ = reply.send(Ok(()));
                Ok(true)
            }
            command => self.handle_role_command(command).await,
        }
    }

    async fn set_muted(&mut self, role_id: RoleId, muted: bool) -> Result<bool, WorkerError> {
        if role_id != self.role_id {
            return Ok(true);
        }
        self.state.local_muted.store(muted, Ordering::Release);
        if matches!(
            self.state.connection(),
            ConnectionState::Closed | ConnectionState::Failed
        ) || self.engine.is_none()
        {
            return Ok(true);
        }
        let engine = self.engine_mut()?;
        engine.advance_now(Instant::now());
        engine
            .set_muted(muted)
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        self.flush_engine().await
    }

    async fn handle_role_command(&mut self, command: Command) -> Result<bool, WorkerError> {
        if self.state.connection() == ConnectionState::Failed {
            return self.handle_failed_command(command).await;
        }
        if self.state.connection() == ConnectionState::Closed {
            return self.handle_closed_command(command).await;
        }
        match command {
            Command::CaptureReady { attempt_id, count } => {
                if attempt_id == self.attempt_id
                    && self.state.connection() == ConnectionState::SecureReady
                    && self.engine.is_some()
                {
                    self.engine_mut()?.advance_now(Instant::now());
                    self.consume_capture(count)?;
                    self.flush_engine().await
                } else {
                    self.discard_capture(count);
                    Ok(true)
                }
            }
            Command::ExternalFailure {
                role_id,
                worker_error,
            } => {
                if role_id == self.role_id && self.role.is_some() {
                    self.publish_failure(worker_error);
                }
                Ok(true)
            }
            #[cfg(test)]
            Command::TriggerFatalIo => Err(error(WorkerErrorCategory::Io)),
            #[cfg(test)]
            Command::InvalidateAudioSender => {
                self.engine_mut()?.invalidate_audio_sender();
                Ok(true)
            }
            Command::Finish { attempt_id } => {
                if attempt_id != self.attempt_id || self.role.is_none() {
                    return Ok(true);
                }
                if let Some(engine) = self.engine.as_mut() {
                    engine.advance_now(Instant::now());
                    engine
                        .finish()
                        .map_err(|_| error(WorkerErrorCategory::Engine))?;
                    self.flush_engine().await
                } else {
                    Ok(true)
                }
            }
            Command::CreateOffer { attempt_id, reply } => {
                if !self.current_attempt(attempt_id, &reply) {
                    return Ok(true);
                }
                let mut result = self
                    .engine_mut()?
                    .create_offer()
                    .map_err(|_| error(WorkerErrorCategory::Engine));
                if result.is_ok()
                    && let Err(worker_error) = self.flush_engine().await
                {
                    result = Err(worker_error);
                }
                let failed = result.as_ref().err().copied();
                let _ = reply.send(AttemptReply { attempt_id, result });
                failed.map_or(Ok(true), Err)
            }
            Command::AcceptOffer {
                attempt_id,
                offer,
                reply,
            } => {
                if !self.current_attempt(attempt_id, &reply) {
                    return Ok(true);
                }
                let mut result = ValidatedOffer::parse(&offer)
                    .map_err(|_| error(WorkerErrorCategory::Signalling))
                    .and_then(|validated| {
                        self.set_remote_candidates(candidate_set(validated.candidate_addresses())?);
                        self.engine_mut()?
                            .accept_offer(validated)
                            .map_err(|_| error(WorkerErrorCategory::Engine))
                    });
                if result.is_ok()
                    && let Err(worker_error) = self.flush_engine().await
                {
                    result = Err(worker_error);
                }
                let failed = result.as_ref().err().copied();
                let _ = reply.send(AttemptReply { attempt_id, result });
                failed.map_or(Ok(true), Err)
            }
            Command::AcceptAnswer {
                attempt_id,
                answer,
                readiness_deadline,
                reply,
            } => {
                if !self.current_attempt(attempt_id, &reply) {
                    return Ok(true);
                }
                if readiness_deadline.is_some() {
                    self.readiness_deadline = readiness_deadline;
                }
                let mut result =
                    if readiness_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                        Err(error(WorkerErrorCategory::Timeout))
                    } else {
                        ValidatedAnswer::parse(&answer)
                            .map_err(|_| error(WorkerErrorCategory::Signalling))
                            .and_then(|validated| {
                                self.set_remote_candidates(candidate_set(
                                    validated.candidate_addresses(),
                                )?);
                                self.engine_mut()?
                                    .accept_answer(validated)
                                    .map_err(|_| error(WorkerErrorCategory::Engine))
                            })
                    };
                if result.is_ok()
                    && let Err(worker_error) = self.flush_engine().await
                {
                    result = Err(worker_error);
                }
                #[cfg(test)]
                if result.is_ok() {
                    self.record(RouteTrace::AnswerApplied);
                }
                let failed = result.as_ref().err().copied();
                let _ = reply.send(AttemptReply { attempt_id, result });
                failed.map_or(Ok(true), Err)
            }
            Command::AcceptReply {
                role_id,
                admission,
                timeout,
                offer,
                credentials,
                reply,
            } => {
                let result = if role_id == self.role_id && self.role == Some(Role::Minter) {
                    self.accept_reply(&admission, timeout, offer, credentials)
                        .await
                } else {
                    Err(ReplyError::NotListening)
                };
                let _ = reply.send(result);
                Ok(true)
            }
            Command::AwaitContact { waiting, reply } => {
                self.waiting = Some(waiting);
                let _ = reply.send(Ok(()));
                Ok(true)
            }
            Command::AcceptDirectOffer {
                role_id,
                lease,
                offer,
                reply,
            } => {
                let result = if role_id == self.role_id && self.role == Some(Role::Minter) {
                    self.accept_direct_offer(lease, offer, None).await
                } else {
                    Err(RejectReason::LocalSetup)
                };
                let _ = reply.send(result);
                Ok(true)
            }
            Command::AttachReservation {
                attempt,
                reservation,
                reply,
            } => {
                self.attach_reservation(attempt, reservation).await;
                let _ = reply.send(());
                Ok(true)
            }
            Command::RetireLease { attempt, reply } => {
                if self.is_current_direct_attempt(attempt) {
                    let _ = self.retire_to_dormant().await;
                }
                let _ = reply.send(());
                Ok(true)
            }
            Command::ArmOneSession { attempt_id, reply } => {
                let result = if attempt_id == self.attempt_id && self.role == Some(Role::Minter) {
                    self.one_session = true;
                    Ok(())
                } else {
                    Err(error(WorkerErrorCategory::Protocol))
                };
                let _ = reply.send(result);
                Ok(true)
            }
            Command::ReplaceAttempt(reply) => {
                if self.one_session_consumed() {
                    let _ = reply.send(Err(error(WorkerErrorCategory::Protocol)));
                    return Ok(true);
                }
                let result = self.replace_attempt().await;
                let failed = result.as_ref().err().copied();
                let _ = reply.send(result);
                failed.map_or(Ok(true), Err)
            }
            #[cfg(test)]
            Command::Barrier(reply) => {
                let _ = reply.send(Ok(()));
                Ok(true)
            }
            #[cfg(test)]
            Command::SendRaw { contents, reply } => {
                let result = self.send_raw(&contents).await;
                let failed = result.as_ref().err().copied();
                let _ = reply.send(result);
                failed.map_or(Ok(true), Err)
            }
            Command::SetMuted { .. }
            | Command::ActivateRole { .. }
            | Command::RetireRole(_)
            | Command::RetireRoleUnlessSecure(_)
            | Command::Shutdown(_) => unreachable!(),
            #[cfg(test)]
            Command::InjectReceiveErrors { .. }
            | Command::FloodDiagnostics { .. }
            | Command::SendRawTo(..)
            | Command::PretendInterrupted => unreachable!(),
        }
    }

    async fn handle_closed_command(&mut self, command: Command) -> Result<bool, WorkerError> {
        let closed_error = error(WorkerErrorCategory::Protocol);
        match command {
            Command::CaptureReady { count, .. } => {
                self.discard_capture(count);
                Ok(true)
            }
            Command::Finish { .. } => Ok(true),
            Command::ExternalFailure {
                role_id,
                worker_error,
            } => {
                if role_id == self.role_id {
                    self.publish_failure(worker_error);
                }
                Ok(true)
            }
            Command::CreateOffer { attempt_id, reply } => {
                let _ = reply.send(AttemptReply {
                    attempt_id,
                    result: Err(closed_error),
                });
                Ok(true)
            }
            Command::AcceptOffer {
                attempt_id, reply, ..
            } => {
                let _ = reply.send(AttemptReply {
                    attempt_id,
                    result: Err(closed_error),
                });
                Ok(true)
            }
            Command::AcceptAnswer {
                attempt_id, reply, ..
            } => {
                let _ = reply.send(AttemptReply {
                    attempt_id,
                    result: Err(closed_error),
                });
                Ok(true)
            }
            Command::AcceptDirectOffer { reply, .. } => {
                let _ = reply.send(Err(RejectReason::LocalSetup));
                Ok(true)
            }
            Command::AcceptReply { reply, .. } => {
                let _ = reply.send(Err(ReplyError::NotListening));
                Ok(true)
            }
            Command::AwaitContact { reply, .. } => {
                let _ = reply.send(Err(closed_error));
                Ok(true)
            }
            Command::AttachReservation {
                reservation, reply, ..
            } => {
                drop(reservation);
                let _ = reply.send(());
                Ok(true)
            }
            Command::RetireLease { reply, .. } => {
                let _ = reply.send(());
                Ok(true)
            }
            Command::ArmOneSession { attempt_id, reply } => {
                let result = if attempt_id == self.attempt_id && self.role == Some(Role::Minter) {
                    self.one_session = true;
                    Ok(())
                } else {
                    Err(closed_error)
                };
                let _ = reply.send(result);
                Ok(true)
            }
            Command::ReplaceAttempt(reply) => {
                if self.one_session_consumed() {
                    let _ = reply.send(Err(closed_error));
                    return Ok(true);
                }
                let result = self.replace_attempt().await;
                let failed = result.as_ref().err().copied();
                let _ = reply.send(result);
                failed.map_or(Ok(true), Err)
            }
            #[cfg(test)]
            Command::Barrier(reply) => {
                let _ = reply.send(Ok(()));
                Ok(true)
            }
            #[cfg(test)]
            Command::SendRaw { reply, .. } => {
                let _ = reply.send(Err(closed_error));
                Ok(true)
            }
            #[cfg(test)]
            Command::TriggerFatalIo | Command::InvalidateAudioSender => Ok(true),
            Command::SetMuted { .. }
            | Command::ActivateRole { .. }
            | Command::RetireRole(_)
            | Command::RetireRoleUnlessSecure(_)
            | Command::Shutdown(_) => unreachable!(),
            #[cfg(test)]
            Command::InjectReceiveErrors { .. }
            | Command::FloodDiagnostics { .. }
            | Command::SendRawTo(..)
            | Command::PretendInterrupted => unreachable!(),
        }
    }

    async fn handle_failed_command(&mut self, command: Command) -> Result<bool, WorkerError> {
        let attempt_error = self
            .state
            .error()
            .unwrap_or_else(|| error(WorkerErrorCategory::Engine));
        match command {
            Command::CaptureReady { count, .. } => {
                self.discard_capture(count);
                Ok(true)
            }
            Command::Finish { .. } | Command::ExternalFailure { .. } => Ok(true),
            Command::CreateOffer { attempt_id, reply } => {
                let _ = reply.send(AttemptReply {
                    attempt_id,
                    result: Err(attempt_error),
                });
                Ok(true)
            }
            Command::AcceptOffer {
                attempt_id, reply, ..
            } => {
                let _ = reply.send(AttemptReply {
                    attempt_id,
                    result: Err(attempt_error),
                });
                Ok(true)
            }
            Command::AcceptAnswer {
                attempt_id, reply, ..
            } => {
                let _ = reply.send(AttemptReply {
                    attempt_id,
                    result: Err(attempt_error),
                });
                Ok(true)
            }
            Command::AcceptDirectOffer {
                role_id,
                lease,
                offer,
                reply,
            } => {
                if role_id != self.role_id
                    || self.role != Some(Role::Minter)
                    || self.one_session_consumed()
                {
                    let _ = reply.send(Err(RejectReason::LocalSetup));
                    return Ok(true);
                }
                let _ = self.retire_to_dormant().await;
                let result = self.accept_direct_offer(lease, offer, None).await;
                let _ = reply.send(result);
                Ok(true)
            }
            Command::AcceptReply {
                role_id,
                admission,
                timeout,
                offer,
                credentials,
                reply,
            } => {
                if role_id != self.role_id
                    || self.role != Some(Role::Minter)
                    || self.one_session_consumed()
                {
                    let _ = reply.send(Err(ReplyError::NotListening));
                    return Ok(true);
                }
                let _ = self.retire_to_dormant().await;
                let result = self
                    .accept_reply(&admission, timeout, offer, credentials)
                    .await;
                let _ = reply.send(result);
                Ok(true)
            }
            Command::AwaitContact { reply, .. } => {
                let _ = reply.send(Err(attempt_error));
                Ok(true)
            }
            Command::AttachReservation {
                reservation, reply, ..
            } => {
                drop(reservation);
                let _ = reply.send(());
                Ok(true)
            }
            Command::RetireLease { attempt, reply } => {
                if self.is_current_direct_attempt(attempt) {
                    let _ = self.retire_to_dormant().await;
                }
                let _ = reply.send(());
                Ok(true)
            }
            Command::ArmOneSession { reply, .. } => {
                let _ = reply.send(Err(attempt_error));
                Ok(true)
            }
            Command::ReplaceAttempt(reply) => {
                if self.one_session_consumed() {
                    let _ = reply.send(Err(attempt_error));
                    return Ok(true);
                }
                let result = self.replace_attempt().await;
                let failed = result.as_ref().err().copied();
                let _ = reply.send(result);
                failed.map_or(Ok(true), Err)
            }
            #[cfg(test)]
            Command::Barrier(reply) => {
                let _ = reply.send(Err(attempt_error));
                Ok(true)
            }
            #[cfg(test)]
            Command::SendRaw { reply, .. } => {
                let _ = reply.send(Err(attempt_error));
                Ok(true)
            }
            #[cfg(test)]
            Command::TriggerFatalIo | Command::InvalidateAudioSender => Ok(true),
            Command::SetMuted { .. }
            | Command::ActivateRole { .. }
            | Command::RetireRole(_)
            | Command::RetireRoleUnlessSecure(_)
            | Command::Shutdown(_) => unreachable!(),
            #[cfg(test)]
            Command::InjectReceiveErrors { .. }
            | Command::FloodDiagnostics { .. }
            | Command::SendRawTo(..)
            | Command::PretendInterrupted => unreachable!(),
        }
    }

    fn current_attempt<T>(
        &self,
        attempt_id: AttemptId,
        reply: &SyncSender<AttemptReply<T>>,
    ) -> bool {
        if attempt_id == self.attempt_id {
            true
        } else {
            let _ = reply.send(AttemptReply {
                attempt_id,
                result: Err(error(WorkerErrorCategory::Protocol)),
            });
            false
        }
    }

    fn discard_capture(&mut self, mut remaining: usize) {
        while remaining > 0 {
            if self.capture.try_pop().is_none() {
                return;
            }
            remaining -= 1;
        }
    }

    fn consume_capture(&mut self, mut remaining: usize) -> Result<(), WorkerError> {
        let mut samples = [0.0; COMMAND_SAMPLE_CHUNK];
        while remaining > 0 {
            let wanted = remaining.min(samples.len());
            let popped = self.capture.pop_slice(&mut samples[..wanted]);
            if popped == 0 {
                return Err(error(WorkerErrorCategory::Protocol));
            }
            remaining -= popped;
            let result = self.engine_mut().and_then(|engine| {
                engine
                    .push_samples(&samples[..popped])
                    .map_err(|_| error(WorkerErrorCategory::Engine))
            });
            if let Err(worker_error) = result {
                self.discard_capture(remaining);
                return Err(worker_error);
            }
        }
        Ok(())
    }

    async fn handle_datagram(
        &mut self,
        source: SocketAddr,
        destination: SocketAddr,
        contents: &[u8],
    ) -> Result<bool, WorkerError> {
        if let Some(waiting) = self.waiting.take_if(|waiting| {
            waiting.expires > Instant::now() && waiting.is_contact(source, contents)
        }) {
            self.begin_contact(&waiting)?;
        }
        if self.waiting.is_some() {
            return Ok(true);
        }
        if !self.remote_candidates.contains(&source) {
            return Ok(true);
        }
        #[cfg(test)]
        self.record(RouteTrace::Receive {
            protocol: Protocol::Udp,
            source,
            destination,
        });
        match self
            .engine_mut()?
            .handle_datagram(Instant::now(), source, destination, contents)
        {
            Ok(()) => self.flush_engine().await,
            Err(engine_error)
                if engine_error.classify_datagram() == DatagramErrorClass::Discard =>
            {
                self.flush_engine().await
            }
            Err(_) => {
                let _ = self.flush_engine().await;
                Err(error(WorkerErrorCategory::Engine))
            }
        }
    }

    fn begin_contact(&mut self, waiting: &WaitingForContact) -> Result<(), WorkerError> {
        let now = Instant::now();
        let answer = ValidatedAnswer::parse(&waiting.answer)
            .map_err(|_| error(WorkerErrorCategory::Signalling))?;
        self.state.contacted.store(true, Ordering::Release);
        self.diagnose(Diagnostic::ReplyContact {
            attempt: self.attempt_id,
        });
        self.set_remote_candidates(candidate_set(answer.candidate_addresses())?);
        self.readiness_deadline = Some(now + RESERVATION_TIMEOUT);
        self.engine_mut()?
            .accept_first_contact(now, answer)
            .map_err(|_| error(WorkerErrorCategory::Engine))
    }

    async fn accept_reply(
        &mut self,
        admission: &Admission,
        timeout: Duration,
        offer: String,
        credentials: IceCreds,
    ) -> Result<AttemptId, ReplyError> {
        let now = Instant::now();
        let reservation = match self.occupancy.take_if(|_| self.interrupted) {
            Some(lost) => {
                let reservation =
                    Reservation::replacing(&lost, now, timeout).map_err(|_| ReplyError::Setup)?;
                self.retire_to_dormant()
                    .await
                    .map_err(|_| ReplyError::Setup)?;
                reservation
            }
            None => admission
                .reserve(now, timeout)
                .map_err(|refusal| match refusal {
                    Refusal::Busy => ReplyError::Busy,
                    Refusal::Full => ReplyError::Full,
                })?,
        };
        let attempt = self
            .accept_direct_offer(reservation.lease(), offer, Some(credentials))
            .await
            .map_err(|_| ReplyError::Setup)?;
        let attempt_id = attempt.identity.attempt_id;
        self.diagnose(Diagnostic::ReplyAccepted {
            attempt: attempt_id,
        });
        self.attach_reservation(attempt.identity, reservation).await;
        Ok(attempt_id)
    }

    #[cfg(test)]
    async fn send_raw(&self, contents: &[u8]) -> Result<(), WorkerError> {
        let destination = *self
            .remote_candidates
            .first()
            .ok_or_else(|| error(WorkerErrorCategory::Routing))?;
        let socket = self
            .sockets
            .first()
            .ok_or_else(|| error(WorkerErrorCategory::Routing))?;
        let sent = socket
            .send_to(contents, destination)
            .await
            .map_err(|_| error(WorkerErrorCategory::Io))?;
        if sent != contents.len() {
            return Err(error(WorkerErrorCategory::Io));
        }
        Ok(())
    }

    async fn add_local_candidates(&mut self) -> Result<(), WorkerError> {
        let addresses = self.local_addresses.clone();
        for address in addresses {
            let added = self
                .engine_mut()?
                .add_local_candidate(address)
                .map_err(|_| error(WorkerErrorCategory::Engine))?;
            if !added {
                return Err(error(WorkerErrorCategory::Configuration));
            }
            self.flush_engine().await?;
        }
        self.diagnose_local_candidates();
        Ok(())
    }

    fn diagnose_local_candidates(&mut self) {
        self.diagnose(Diagnostic::LocalCandidates {
            attempt: self.attempt_id,
            addresses: self.local_addresses.clone(),
        });
    }

    fn set_remote_candidates(&mut self, remote_candidates: Vec<SocketAddr>) {
        self.diagnose(Diagnostic::RemoteCandidates {
            attempt: self.attempt_id,
            addresses: remote_candidates.clone(),
        });
        self.remote_candidates = remote_candidates;
    }

    fn record_receive_error(&mut self, socket_index: usize, io_error: &io::Error, ignored: bool) {
        self.state.receive_errors.fetch_add(1, Ordering::Relaxed);
        let attempt_id = self.attempt_id;
        self.seen_receive_errors
            .retain(|(attempt, ..)| *attempt == attempt_id);
        let key = (
            attempt_id,
            io_error.raw_os_error(),
            self.local_addresses[socket_index],
        );
        if !self.seen_receive_errors.contains(&key) {
            self.seen_receive_errors.push(key);
            self.diagnose(Diagnostic::ReceiveError {
                attempt: self.role.map(|_| attempt_id),
                local: key.2,
                errno: key.1,
                ignored,
            });
        }
    }

    fn record_send_failure(&mut self, local: SocketAddr, remote: SocketAddr, errno: Option<i32>) {
        self.state.send_failures.fetch_add(1, Ordering::Relaxed);
        let attempt = self.attempt_id;
        self.seen_send_failures
            .retain(|(seen_attempt, ..)| *seen_attempt == attempt);
        let key = (attempt, errno, local, remote);
        if !self.seen_send_failures.contains(&key) {
            self.seen_send_failures.push(key);
            self.diagnose(Diagnostic::SendFailure {
                attempt,
                local,
                remote,
                errno,
            });
        }
    }

    async fn handle_timeout(&mut self) -> Result<bool, WorkerError> {
        #[cfg(test)]
        self.record(RouteTrace::Timeout);
        self.engine_mut()?
            .handle_timeout(Instant::now())
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        self.flush_engine().await
    }

    async fn flush_engine(&mut self) -> Result<bool, WorkerError> {
        let transmits = self.engine_mut()?.take_transmits();
        self.send_transmits(transmits).await?;
        self.publish_engine_events().await
    }

    async fn send_transmits(&mut self, transmits: Vec<Transmit>) -> Result<(), WorkerError> {
        for transmit in transmits {
            let socket_index =
                validate_transmit(&transmit, &self.local_addresses, &self.remote_candidates)?;
            let result = self.send_transmit(socket_index, &transmit).await;
            if !matches!(result, Ok(sent) if sent == transmit.contents.len()) {
                let errno = result.err().and_then(|io_error| io_error.raw_os_error());
                self.record_send_failure(transmit.source, transmit.destination, errno);
            }
            #[cfg(test)]
            self.record(RouteTrace::Transmit {
                protocol: transmit.proto,
                source: transmit.source,
                destination: transmit.destination,
                close_notify: transmit.contents.starts_with(&[21, 0xfe, 0xfd]),
                contents: Arc::from(transmit.contents.to_vec()),
            });
        }
        Ok(())
    }

    async fn send_transmit(&self, socket_index: usize, transmit: &Transmit) -> io::Result<usize> {
        #[cfg(test)]
        if let Some(io_error) = self
            .trace
            .as_ref()
            .and_then(|trace| trace.take_send_error(&transmit.contents))
        {
            return Err(io_error);
        }
        self.sockets[socket_index]
            .send_to(&transmit.contents, transmit.destination)
            .await
    }

    async fn publish_engine_events(&mut self) -> Result<bool, WorkerError> {
        let events = self.engine_mut()?.take_events();
        for event in events {
            match event {
                EngineEvent::DtlsConnected { .. } => self.diagnose(Diagnostic::DtlsConnected {
                    attempt: self.attempt_id,
                }),
                EngineEvent::IceState(state) => self.diagnose(Diagnostic::IceState {
                    attempt: self.attempt_id,
                    state,
                }),
                EngineEvent::Interrupted => {
                    self.interrupted = true;
                    self.state.interrupted.store(true, Ordering::Release);
                    self.refresh.next = Instant::now();
                    self.diagnose(Diagnostic::Interrupted {
                        attempt: self.attempt_id,
                    });
                }
                EngineEvent::Resumed => {
                    self.interrupted = false;
                    self.state.interrupted.store(false, Ordering::Release);
                    self.diagnose(Diagnostic::Resumed {
                        attempt: self.attempt_id,
                    });
                }
                EngineEvent::SecureReady {
                    local_seat,
                    peer_seat,
                    peer_muted,
                    peer_address,
                } => {
                    if local_seat != self.state.local_seat.load(Ordering::Acquire)
                        || peer_seat != self.state.peer_seat.load(Ordering::Acquire)
                    {
                        return Err(error(WorkerErrorCategory::Protocol));
                    }
                    self.handle_secure_ready(ReadyPayload {
                        local_seat,
                        peer_seat,
                        peer_muted,
                        peer_address,
                    })
                    .await?;
                }
                EngineEvent::PeerMuted(muted) => {
                    self.state.peer_muted.store(muted, Ordering::Release);
                    self.publish(WorkerEvent::PeerMuted {
                        attempt_id: self.attempt_id,
                        muted,
                    });
                }
                EngineEvent::Media { contiguous, .. } => {
                    if !contiguous {
                        self.state.gaps.fetch_add(1, Ordering::Relaxed);
                    }
                }
                EngineEvent::Closed if self.closing => {
                    self.publish_closed();
                    return Ok(false);
                }
                EngineEvent::Closed if self.relisten && self.one_session_consumed() => {
                    self.publish_closed();
                    return Ok(true);
                }
                EngineEvent::Closed
                    if self.reply_attempt
                        && self.role == Some(Role::Minter)
                        && self.state.connection() == ConnectionState::Waiting =>
                {
                    self.retire_to_dormant().await?;
                    return Ok(true);
                }
                EngineEvent::Closed if self.relisten => {
                    self.publish_closed();
                    self.retire_to_dormant().await?;
                }
                EngineEvent::Closed if self.role == Some(Role::Joiner) => {
                    self.publish_closed();
                    return Ok(true);
                }
                EngineEvent::Closed => return Err(error(WorkerErrorCategory::Engine)),
            }
        }
        Ok(true)
    }

    async fn accept_direct_offer(
        &mut self,
        lease: ReservationLease,
        offer: String,
        credentials: Option<IceCreds>,
    ) -> Result<DirectAttempt, RejectReason> {
        let reply_attempt = credentials.is_some();
        if lease.deadline() <= Instant::now() {
            return Err(RejectReason::LocalSetup);
        }
        if let Some(active) = self.lease {
            if active.deadline() <= Instant::now() {
                self.retire_to_dormant()
                    .await
                    .map_err(|_| RejectReason::LocalSetup)?;
            } else {
                return Err(RejectReason::LocalSetup);
            }
        }

        let validated = ValidatedOffer::parse(&offer).map_err(reject_sdp)?;
        let remote_candidates = candidate_set(validated.candidate_addresses())
            .map_err(|_| RejectReason::UnsupportedSdp)?;
        let role = self.role.ok_or(RejectReason::LocalSetup)?;
        if role != Role::Minter {
            return Err(RejectReason::LocalSetup);
        }
        let inbound = self.inbound.take().ok_or(RejectReason::LocalSetup)?;
        let mut engine = match Engine::new_recoverable(
            Instant::now(),
            role,
            self.engine_options(credentials),
            self.capture_rate,
            inbound,
        ) {
            Ok(engine) => Box::new(engine),
            Err((_, inbound)) => {
                self.inbound = Some(*inbound);
                return Err(RejectReason::LocalSetup);
            }
        };
        #[cfg(test)]
        self.record(RouteTrace::EngineConstructed);
        if engine
            .set_muted(self.state.local_muted.load(Ordering::Acquire))
            .is_err()
        {
            self.inbound = Some((*engine).into_inbound());
            return Err(RejectReason::LocalSetup);
        }
        for address in &self.local_addresses {
            match engine.add_local_candidate(*address) {
                Ok(true) => {}
                _ => {
                    self.inbound = Some((*engine).into_inbound());
                    return Err(RejectReason::LocalSetup);
                }
            }
        }
        if let Some(public) = self.public.filter(|_| reply_attempt)
            && engine
                .add_public_candidate(public.address.into(), self.local_addresses[0])
                .is_err()
        {
            self.inbound = Some((*engine).into_inbound());
            return Err(RejectReason::LocalSetup);
        }
        let answer = match engine.accept_offer(validated) {
            Ok(answer) => answer,
            Err(_) => {
                self.inbound = Some((*engine).into_inbound());
                return Err(RejectReason::LocalSetup);
            }
        };
        self.diagnose_local_candidates();
        self.set_remote_candidates(remote_candidates);
        self.lease = Some(lease);
        self.readiness_deadline = Some(lease.deadline());
        self.reply_attempt = reply_attempt;
        self.engine = Some(engine);
        if self.flush_engine().await.is_err() {
            let _ = self.retire_to_dormant().await;
            return Err(RejectReason::LocalSetup);
        }
        Ok(DirectAttempt {
            identity: DirectAttemptIdentity {
                lease,
                attempt_id: self.attempt_id,
            },
            answer,
        })
    }

    fn is_current_direct_attempt(&self, attempt: DirectAttemptIdentity) -> bool {
        self.attempt_id == attempt.attempt_id && self.lease == Some(attempt.lease)
    }

    async fn attach_reservation(
        &mut self,
        attempt: DirectAttemptIdentity,
        reservation: Reservation,
    ) {
        if !self.is_current_direct_attempt(attempt) || reservation.lease() != attempt.lease {
            return;
        }
        if attempt.lease.deadline() <= Instant::now() {
            let _ = self.retire_to_dormant().await;
            return;
        }
        self.reservation = Some(reservation);
        self.publish_pending_ready().await;
    }

    async fn handle_secure_ready(&mut self, ready: ReadyPayload) -> Result<(), WorkerError> {
        if self.readiness_expired() {
            return self.expire_readiness().await;
        }
        if self.role == Some(Role::Minter) && self.lease.is_some() {
            self.pending_ready = Some(ready);
            self.publish_pending_ready().await;
        } else {
            self.publish_ready(ready);
        }
        Ok(())
    }

    async fn publish_pending_ready(&mut self) {
        let Some(ready) = self.pending_ready.take() else {
            return;
        };
        let Some(lease) = self.lease else {
            return;
        };
        if lease.deadline() <= Instant::now() {
            let _ = self.retire_to_dormant().await;
            return;
        }
        let Some(reservation) = self.reservation.take() else {
            self.pending_ready = Some(ready);
            return;
        };
        match reservation.commit(Instant::now()) {
            Ok(occupancy) => {
                self.lease = None;
                if self.one_session {
                    *self
                        .one_session_occupancy
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(occupancy);
                } else {
                    self.occupancy = Some(occupancy);
                }
                self.publish_ready(ready);
            }
            Err(_) => {
                let _ = self.retire_to_dormant().await;
            }
        }
    }

    fn publish_ready(&mut self, ready: ReadyPayload) {
        self.readiness_deadline = None;
        self.state
            .peer_muted
            .store(ready.peer_muted, Ordering::Release);
        self.state.publish_peer_address(ready.peer_address);
        self.state
            .secure_attempt
            .store(self.attempt_id, Ordering::Release);
        self.state
            .connection
            .store(ConnectionState::SecureReady as u8, Ordering::Release);
        self.state.publish_capture_admission(self.attempt_id);
        self.diagnose(Diagnostic::SecureReady {
            attempt: self.attempt_id,
            local_seat: ready.local_seat,
            peer_seat: ready.peer_seat,
            peer: ready.peer_address,
        });
        self.publish(WorkerEvent::SecureReady {
            attempt_id: self.attempt_id,
            local_seat: ready.local_seat,
            peer_seat: ready.peer_seat,
            peer_muted: ready.peer_muted,
        });
    }

    fn one_session_consumed(&self) -> bool {
        self.one_session
            && (self.occupancy.is_some()
                || self
                    .one_session_occupancy
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_some())
    }

    async fn retire_to_dormant(&mut self) -> Result<(), WorkerError> {
        self.state.invalidate_capture();
        if self.one_session_consumed() {
            return Ok(());
        }
        self.diagnose_reply_failure();
        let mut result = Ok(());
        if let Some(mut old) = self.engine.take() {
            let _ = old.close();
            let transmits = old.take_transmits();
            if !self.remote_candidates.is_empty() {
                result = self.send_transmits(transmits).await;
            }
            self.inbound = Some((*old).into_inbound());
        }
        self.end_reply_attempt();
        self.remote_candidates.clear();
        self.lease = None;
        self.readiness_deadline = None;
        self.reservation = None;
        self.occupancy = None;
        self.pending_ready = None;
        self.advance_attempt()?;
        self.state
            .reset_role(self.attempt_id, self.role_id, self.role);
        self.publish(WorkerEvent::Waiting {
            attempt_id: self.attempt_id,
        });
        result
    }

    async fn replace_attempt(&mut self) -> Result<(), WorkerError> {
        self.state.invalidate_capture();
        let mut old = self
            .engine
            .take()
            .ok_or_else(|| error(WorkerErrorCategory::Engine))?;
        let _ = old.close();
        let transmits = old.take_transmits();
        if !self.remote_candidates.is_empty() {
            self.send_transmits(transmits).await?;
        }
        self.end_reply_attempt();
        self.remote_candidates.clear();
        let inbound = (*old).into_inbound();
        self.lease = None;
        self.readiness_deadline = None;
        self.reservation = None;
        self.occupancy = None;
        self.pending_ready = None;
        self.advance_attempt()?;
        self.state
            .reset_role(self.attempt_id, self.role_id, self.role);
        self.publish(WorkerEvent::Waiting {
            attempt_id: self.attempt_id,
        });
        let role = self
            .role
            .ok_or_else(|| error(WorkerErrorCategory::Protocol))?;
        let options = self.engine_options(None);
        let mut fresh = Engine::new(Instant::now(), role, options, self.capture_rate, inbound)
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        fresh
            .set_muted(self.state.local_muted.load(Ordering::Acquire))
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        #[cfg(test)]
        self.record(RouteTrace::EngineConstructed);
        self.engine = Some(Box::new(fresh));
        self.add_local_candidates().await?;
        Ok(())
    }

    async fn close(&mut self) -> Result<(), WorkerError> {
        self.state.invalidate_capture();
        self.closing = true;
        self.readiness_deadline = None;
        let Some(engine) = self.engine.as_mut() else {
            self.publish_closed();
            return Ok(());
        };
        engine
            .close()
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        if !self.remote_candidates.is_empty() {
            let _ = self.flush_engine().await?;
        } else {
            self.engine_mut()?.take_transmits();
            let _ = self.publish_engine_events().await?;
        }
        self.publish_closed();
        Ok(())
    }

    fn publish_failure(&mut self, worker_error: WorkerError) {
        self.state.invalidate_capture();
        self.end_reply_attempt();
        self.lease = None;
        self.readiness_deadline = None;
        self.reservation = None;
        self.occupancy = None;
        self.pending_ready = None;
        self.state.fail(worker_error);
        self.diagnose(Diagnostic::AttemptFailed {
            attempt: self.attempt_id,
            error: worker_error,
        });
        self.publish(WorkerEvent::Failed {
            attempt_id: self.attempt_id,
            error: worker_error,
        });
    }

    fn publish_closed(&mut self) {
        self.state.invalidate_capture();
        self.state.clear_peer_address();
        if self.state.connection() != ConnectionState::Failed {
            self.state
                .connection
                .store(ConnectionState::Closed as u8, Ordering::Release);
            self.publish(WorkerEvent::Closed {
                attempt_id: self.attempt_id,
            });
        }
    }

    fn publish(&mut self, event: WorkerEvent) {
        let _ = self.events.try_push(event);
    }

    fn diagnose(&mut self, diagnostic: Diagnostic) {
        push_diagnostic(self.diagnostics, &self.state, diagnostic);
    }

    fn engine_ref(&self) -> Result<&Engine, WorkerError> {
        self.engine
            .as_deref()
            .ok_or_else(|| error(WorkerErrorCategory::Engine))
    }

    fn engine_mut(&mut self) -> Result<&mut Engine, WorkerError> {
        self.engine
            .as_deref_mut()
            .ok_or_else(|| error(WorkerErrorCategory::Engine))
    }

    #[cfg(test)]
    fn record(&self, entry: RouteTrace) {
        if let Some(trace) = &self.trace {
            trace.record(entry);
        }
    }
}

enum Wake {
    Command(Option<Command>),
    Datagram((usize, io::Result<(usize, SocketAddr)>)),
    Timeout,
}

async fn sleep_until_some(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(TokioInstant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

async fn receive_from_any(
    sockets: &[UdpSocket],
    buffer: &mut [u8],
    cursor: &mut usize,
) -> (usize, io::Result<(usize, SocketAddr)>) {
    poll_fn(|context| {
        for offset in 0..sockets.len() {
            let index = (*cursor + offset) % sockets.len();
            let mut read_buffer = ReadBuf::new(buffer);
            match sockets[index].poll_recv_from(context, &mut read_buffer) {
                Poll::Ready(result) => {
                    *cursor = (index + 1) % sockets.len();
                    return Poll::Ready((
                        index,
                        result.map(|source| (read_buffer.filled().len(), source)),
                    ));
                }
                Poll::Pending => {}
            }
        }
        Poll::Pending
    })
    .await
}

fn normalise_addresses(addresses: &[Ipv4Addr]) -> Result<Vec<Ipv4Addr>, WorkerError> {
    let mut seen = std::collections::HashSet::new();
    let addresses: Vec<_> = addresses
        .iter()
        .copied()
        .filter(|address| seen.insert(*address))
        .collect();
    if !(1..=MAX_HOSTS).contains(&addresses.len())
        || addresses.iter().any(|address| !usable_ipv4(*address))
    {
        return Err(error(WorkerErrorCategory::Configuration));
    }
    Ok(addresses)
}

fn usable_ipv4(address: Ipv4Addr) -> bool {
    !address.is_unspecified()
        && !address.is_multicast()
        && !address.is_broadcast()
        && !address.is_link_local()
}

fn usable_interface_ipv4(address: &Ifv4Addr) -> bool {
    if !usable_ipv4(address.ip) || address.broadcast == Some(address.ip) {
        return false;
    }
    let network = u32::from(address.ip) & u32::from(address.netmask);
    address.prefixlen >= 31 || network != u32::from(address.ip)
}

fn bind_udp_sockets(addresses: &[Ipv4Addr]) -> Diagnosed<Result<Vec<StdUdpSocket>, WorkerError>> {
    let addresses = match normalise_addresses(addresses) {
        Ok(addresses) => addresses,
        Err(worker_error) => return Err(worker_error).into(),
    };
    let (sockets, diagnostics) = bind_each(addresses, |address| {
        bind_udp(address).map_err(|error| (SocketKind::Udp, error))
    });
    Diagnosed {
        value: if sockets.is_empty() {
            Err(error(WorkerErrorCategory::Configuration))
        } else {
            Ok(sockets)
        },
        diagnostics,
    }
}

fn bind_socket_pairs(
    addresses: &[Ipv4Addr],
) -> Diagnosed<Result<Vec<(StdUdpSocket, StdTcpListener)>, DirectError>> {
    let Ok(addresses) = normalise_addresses(addresses) else {
        return Err(DirectError::Configuration).into();
    };
    let (pairs, diagnostics) = bind_each(addresses, |address| {
        let socket = bind_udp(address).map_err(|error| (SocketKind::Udp, error))?;
        let listener = bind_tcp(address).map_err(|error| (SocketKind::Tcp, error))?;
        Ok((socket, listener))
    });
    Diagnosed {
        value: if pairs.is_empty() {
            Err(DirectError::Configuration)
        } else {
            Ok(pairs)
        },
        diagnostics,
    }
}

fn bind_each<T>(
    addresses: Vec<Ipv4Addr>,
    bind: impl Fn(Ipv4Addr) -> Result<T, (SocketKind, io::Error)>,
) -> (Vec<T>, Vec<Stamped>) {
    let mut diagnostics = vec![Stamped::now(Diagnostic::Addresses(addresses.clone()))];
    let mut bound = Vec::new();
    for address in addresses {
        match bind(address) {
            Ok(item) => bound.push(item),
            Err((socket, error)) => diagnostics.push(Stamped::now(Diagnostic::BindFailed {
                address,
                socket,
                errno: error.raw_os_error(),
            })),
        }
    }
    (bound, diagnostics)
}

fn bind_udp(address: Ipv4Addr) -> io::Result<StdUdpSocket> {
    let socket = StdUdpSocket::bind((address, 0))?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn bind_tcp(address: Ipv4Addr) -> io::Result<StdTcpListener> {
    let listener = StdTcpListener::bind((address, 0))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn reject_sdp(error: sdp::Error) -> RejectReason {
    match error {
        sdp::Error::Malformed => RejectReason::MalformedSdp,
        sdp::Error::Unsupported => RejectReason::UnsupportedSdp,
    }
}

fn candidate_set(candidates: &[SocketAddr]) -> Result<Vec<SocketAddr>, WorkerError> {
    if !(1..=MAX_ADDRESSES).contains(&candidates.len()) {
        return Err(error(WorkerErrorCategory::Routing));
    }
    Ok(candidates.to_vec())
}

fn is_candidate_route_error(error: &io::Error) -> bool {
    let Some(raw) = error.raw_os_error() else {
        return false;
    };
    [
        Errno::CONNREFUSED,
        Errno::CONNRESET,
        Errno::HOSTDOWN,
        Errno::HOSTUNREACH,
        Errno::NETDOWN,
        Errno::NETUNREACH,
    ]
    .iter()
    .any(|errno| errno.raw_os_error() == raw)
}

fn validate_transmit(
    transmit: &Transmit,
    local_addresses: &[SocketAddr],
    remote_candidates: &[SocketAddr],
) -> Result<usize, WorkerError> {
    if transmit.proto != Protocol::Udp {
        return Err(error(WorkerErrorCategory::Protocol));
    }
    let socket_index = local_addresses
        .iter()
        .position(|address| *address == transmit.source)
        .ok_or_else(|| error(WorkerErrorCategory::Routing))?;
    if !remote_candidates.contains(&transmit.destination) {
        return Err(error(WorkerErrorCategory::Routing));
    }
    Ok(socket_index)
}

fn error(category: WorkerErrorCategory) -> WorkerError {
    let message = match category {
        WorkerErrorCategory::Configuration => "direct worker configuration failed",
        WorkerErrorCategory::Signalling => "direct signalling validation failed",
        WorkerErrorCategory::Routing => "direct datagram route was rejected",
        WorkerErrorCategory::Protocol => "direct worker protocol state was rejected",
        WorkerErrorCategory::Engine => "direct secure engine failed",
        WorkerErrorCategory::Io => "direct datagram I/O failed",
        WorkerErrorCategory::Panic => "direct worker panicked",
        WorkerErrorCategory::Timeout => "direct secure readiness timed out",
    };
    WorkerError {
        category,
        message,
        errno: None,
    }
}

fn io_failure(io_error: &io::Error) -> WorkerError {
    WorkerError {
        errno: io_error.raw_os_error(),
        ..error(WorkerErrorCategory::Io)
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
struct Trace {
    entries: Arc<std::sync::Mutex<Vec<RouteTrace>>>,
    send_errors: Arc<std::sync::Mutex<Vec<(PacketMatch, i32)>>>,
}

#[cfg(test)]
type PacketMatch = fn(&[u8]) -> bool;

#[cfg(test)]
fn is_close_notify(contents: &[u8]) -> bool {
    contents.starts_with(&[21, 0xfe, 0xfd])
}

#[cfg(test)]
fn is_media(contents: &[u8]) -> bool {
    contents.len() > 1 && contents[0] & 0b1100_0000 == 0b1000_0000 && contents[1] & 0x7f == 111
}

#[cfg(test)]
impl Trace {
    fn record(&self, entry: RouteTrace) {
        self.entries.lock().unwrap().push(entry);
    }

    fn entries(&self) -> Vec<RouteTrace> {
        self.entries.lock().unwrap().clone()
    }

    fn fail_next_send(&self, matches: PacketMatch, errno: Errno) {
        self.send_errors
            .lock()
            .unwrap()
            .push((matches, errno.raw_os_error()));
    }

    fn take_send_error(&self, contents: &[u8]) -> Option<io::Error> {
        let mut send_errors = self.send_errors.lock().unwrap();
        let index = send_errors
            .iter()
            .position(|(matches, _)| matches(contents))?;
        Some(io::Error::from_raw_os_error(send_errors.remove(index).1))
    }

    fn send_errors_pending(&self) -> bool {
        !self.send_errors.lock().unwrap().is_empty()
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
enum RouteTrace {
    EngineConstructed,
    AnswerApplied,
    Timeout,
    Transmit {
        protocol: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        close_notify: bool,
        contents: Arc<[u8]>,
    },
    Receive {
        protocol: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
    },
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::fs;
    use std::net::{Ipv4Addr, UdpSocket as StdUdpSocket};
    use std::thread;

    use ringbuf::traits::{Observer, Split};
    use str0m::net::DatagramSend;
    use tokio::io::AsyncReadExt as _;
    use tokio::net::TcpStream;
    use tokio::time::timeout;

    use crate::audio::codec::Decoder;
    use crate::audio::convolve::Convolver;
    use crate::audio::playback::{Renderer, crossfade_frames, live_core};
    use crate::net::peer_audio::OutboundSender;
    use crate::seat::Direction;
    use crate::tuning::{CONVOLVE_PARTITION_LEN, DRY_LANE_SCALE};

    use super::super::diagnostic::{BootstrapResult, EndpointOutcome, IceState, unstamped};
    use super::*;

    const DEADLINE: Duration = Duration::from_secs(3);

    struct Fixture {
        handle: Handle,
        playout: Option<HeapCons<[f32; 5]>>,
        renderer: Option<Renderer>,
        trace: Trace,
    }

    fn spawn_worker(role: Role) -> Fixture {
        spawn_worker_on(role, vec![Ipv4Addr::LOCALHOST], false)
    }

    fn spawn_worker_with_live_renderer(role: Role, retain_renderer: bool) -> Fixture {
        spawn_worker_on(role, vec![Ipv4Addr::LOCALHOST], retain_renderer)
    }

    fn spawn_worker_on(
        role: Role,
        local_addresses: Vec<Ipv4Addr>,
        retain_renderer: bool,
    ) -> Fixture {
        let sockets = bind_udp_sockets(&local_addresses).value.unwrap();
        spawn_worker_with_sockets(role, local_addresses, sockets, retain_renderer)
    }

    fn spawn_worker_with_sockets(
        role: Role,
        local_addresses: Vec<Ipv4Addr>,
        sockets: Vec<StdUdpSocket>,
        retain_renderer: bool,
    ) -> Fixture {
        let trace = Trace::default();
        let playout_overflows = Arc::new(AtomicU64::new(0));
        let (playout, consumer, reset, renderer) = if retain_renderer {
            let core = live_core(48_000, 2, 1 << 16, 1 << 16, 1 << 16);
            (core.playout, None, core.reset, Some(core.renderer))
        } else {
            let (playout, consumer) = HeapRb::<[f32; 5]>::new(1 << 16).split();
            let reset = live_core(48_000, 1, 1, 1, 1).reset;
            (playout, Some(consumer), reset, None)
        };
        let handle = start_role(
            WorkerInput {
                stun_servers: Vec::new(),
                local_addresses: local_addresses.into(),
                capture_rate: 48_000,
                output_rate: 48_000,
                brirs: Brirs::prepare(48_000).unwrap(),
                playout,
                reset,
                playout_overflows,
            },
            role,
            sockets,
            None,
            EngineStart::Eager,
            Some(trace.clone()),
        )
        .unwrap();
        Fixture {
            handle,
            playout: consumer,
            renderer,
            trace,
        }
    }

    fn negotiate(joiner: &Handle, minter: &Handle) {
        let offer = joiner.create_offer().unwrap();
        let answer = minter.accept_offer(offer).unwrap();
        joiner.accept_answer(answer).unwrap();
    }

    fn add_second_candidate(sdp: &str) -> String {
        let mut lines = sdp.lines().map(str::to_owned).collect::<Vec<_>>();
        let position = lines
            .iter()
            .position(|line| line.starts_with("a=candidate:"))
            .unwrap();
        let mut fields = lines[position]
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        fields[0] = "a=candidate:second".to_owned();
        fields[5] = "65534".to_owned();
        lines.insert(position + 1, fields.join(" "));
        format!("{}\r\n", lines.join("\r\n"))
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

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + DEADLINE;
        while !condition() {
            assert!(Instant::now() < deadline, "condition missed local deadline");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_ready(left: &Handle, right: &Handle) {
        wait_for(|| {
            left.connection() == ConnectionState::SecureReady
                && right.connection() == ConnectionState::SecureReady
        });
    }

    fn pcm_frame(frame_index: usize) -> Vec<f32> {
        (0..480)
            .map(|sample| {
                let index = frame_index * 480 + sample;
                let time = index as f32 / 48_000.0;
                0.2 * (TAU * 220.0 * time).sin() + 0.1 * (TAU * 880.0 * time).sin()
            })
            .collect()
    }

    fn expected_ahead(frame: &[f32]) -> Vec<[f32; 5]> {
        let mut sender = OutboundSender::new(48_000);
        sender.push(frame);
        let packet = sender.next_packet().unwrap();
        let decoded = Decoder::new().unwrap().decode(&packet).unwrap().to_vec();
        let block_len = decoded.len() / CONVOLVE_PARTITION_LEN * CONVOLVE_PARTITION_LEN;
        let decoded = &decoded[..block_len];
        let brirs = Brirs::prepare(48_000).unwrap();
        let mut centre = Convolver::new(brirs.centre().ir());
        let mut ahead = Convolver::new(brirs.seat_for(Direction::Ahead).ir());
        let mut centre_l = vec![0.0; block_len];
        let mut centre_r = vec![0.0; block_len];
        let mut ahead_l = vec![0.0; block_len];
        let mut ahead_r = vec![0.0; block_len];
        centre.process(decoded, &mut centre_l, &mut centre_r);
        ahead.process(decoded, &mut ahead_l, &mut ahead_r);
        let fade_frames = crossfade_frames(48_000);
        (0..block_len)
            .map(|index| {
                let dry = decoded[index] * DRY_LANE_SCALE;
                let weight = (index + 1) as f32 / fade_frames as f32;
                [
                    dry,
                    centre_l[index],
                    centre_r[index],
                    dry * (1.0 - weight) + ahead_l[index] * weight,
                    dry * (1.0 - weight) + ahead_r[index] * weight,
                ]
            })
            .collect()
    }

    fn shutdown_pair(left: Fixture, right: Fixture) {
        left.handle.shutdown().unwrap();
        let right_result = right.handle.shutdown();
        assert!(
            right_result.is_ok()
                || right_result.is_err_and(|error| error.category == WorkerErrorCategory::Engine)
        );
    }

    fn direct_worker_input() -> (SessionInput, HeapCons<[f32; 5]>) {
        let (input, consumer, _) = direct_worker_input_with_playout(1 << 16);
        (input, consumer)
    }

    fn direct_worker_input_with_playout(
        capacity: usize,
    ) -> (SessionInput, HeapCons<[f32; 5]>, Arc<AtomicU64>) {
        let playout_overflows = Arc::new(AtomicU64::new(0));
        let (playout, consumer) = HeapRb::<[f32; 5]>::new(capacity).split();
        let reset = live_core(48_000, 1, 1, 1, 1).reset;
        (
            SessionInput {
                stun_servers: Vec::new(),
                local_addresses: vec![Ipv4Addr::LOCALHOST].into(),
                capture_rate: 48_000,
                output_rate: 48_000,
                brirs: Brirs::prepare(48_000).unwrap(),
                playout,
                reset,
                playout_overflows: playout_overflows.clone(),
            },
            consumer,
            playout_overflows,
        )
    }

    fn mint_traced(input: SessionInput, trace: Trace) -> (DirectHandle, MintedCapability) {
        let worker = start_dormant_traced(input.into_worker(), trace).unwrap();
        let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
            panic!("IPv4 expected")
        };
        let capability = worker.mint([endpoint]).unwrap();
        let signalling =
            SignallingThread::spawn(vec![listener], capability.clone(), worker.control()).unwrap();
        (
            DirectHandle {
                worker: Some(worker),
                pending: None,
                strict_router: false,
                signalling: Some(signalling),
                capability: Some(capability.clone()),
                diagnostics: Vec::new(),
            },
            MintedCapability { capability },
        )
    }

    fn mint_one_session_traced(
        input: SessionInput,
        trace: Trace,
    ) -> (DirectHandle, MintedCapability) {
        let worker = start_dormant_traced(input.into_worker(), trace).unwrap();
        let control = worker.arm_one_session().unwrap();
        let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
            panic!("IPv4 expected")
        };
        let capability = worker.mint([endpoint]).unwrap();
        let signalling =
            SignallingThread::spawn_one_session(vec![listener], capability.clone(), control)
                .unwrap();
        (
            DirectHandle {
                worker: Some(worker),
                pending: None,
                strict_router: false,
                signalling: Some(signalling),
                capability: Some(capability.clone()),
                diagnostics: Vec::new(),
            },
            MintedCapability { capability },
        )
    }

    #[test]
    fn idle_worker_mints_retires_and_joins_on_one_thread_and_playout_ring() {
        let (input, mut playout) = direct_worker_input();
        let mut worker = start_idle(input).unwrap();
        let thread_id = worker.worker_thread_id();
        let idle_attempt = worker.attempt_id();

        assert_eq!(worker.connection(), ConnectionState::Idle);

        let minted = worker.activate_minter().unwrap();
        assert_ne!(worker.attempt_id(), idle_attempt);
        let endpoint = minted.endpoint();
        let (joiner_input, _) = direct_worker_input();
        let mut joiner = join_loopback(joiner_input, &minted.uri()).unwrap();
        wait_for(|| {
            worker.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        let first = pcm_frame(0);
        let first_expected = expected_ahead(&first);
        joiner.push_samples(&first).unwrap();
        joiner.finish().unwrap();
        wait_for(|| playout.occupied_len() == first_expected.len());
        assert_eq!(
            std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>(),
            first_expected
        );
        joiner.shutdown().value.unwrap();

        worker.retire_role().unwrap();
        assert_eq!(worker.connection(), ConnectionState::Idle);
        assert_eq!(worker.worker_thread_id(), thread_id);
        assert!(
            std::net::TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err(),
            "retired minter listener remained live"
        );

        let (minter_input, _) = direct_worker_input();
        let (mut minter, capability) = mint_loopback(minter_input).unwrap();
        worker.activate_joiner(&capability.uri()).unwrap();
        wait_for(|| {
            worker.connection() == ConnectionState::SecureReady
                && minter.connection() == ConnectionState::SecureReady
        });
        let second = pcm_frame(1);
        let second_expected = expected_ahead(&second);
        minter.push_samples(&second).unwrap();
        minter.finish().unwrap();
        wait_for(|| playout.occupied_len() == second_expected.len());
        assert_eq!(
            std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>(),
            second_expected
        );
        assert_eq!(worker.worker_thread_id(), thread_id);

        worker.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn secure_minter_refuses_join_role_switch_without_losing_pair_or_listener() {
        let (minter_input, _) = direct_worker_input();
        let (mut minter, capability) = mint_loopback(minter_input).unwrap();
        let endpoint = capability.endpoint();
        let (joiner_input, _) = direct_worker_input();
        let joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        let attempt_id = minter.attempt_id();
        minter.set_muted(true).unwrap();
        wait_for(|| joiner.peer_muted());

        assert_eq!(
            minter.activate_joiner(&capability.uri()),
            Err(JoinError::SecurelyConnected)
        );

        assert_eq!(minter.connection(), ConnectionState::SecureReady);
        assert_eq!(joiner.connection(), ConnectionState::SecureReady);
        assert_eq!(minter.attempt_id(), attempt_id);
        assert_eq!((minter.local_seat(), minter.peer_seat()), (0, 1));
        assert!(minter.muted());
        assert!(joiner.peer_muted());
        assert!(minter.drain_events().contains(&WorkerEvent::SecureReady {
            attempt_id,
            local_seat: 0,
            peer_seat: 1,
            peer_muted: false,
        }));
        drop(
            std::net::TcpStream::connect_timeout(&endpoint, Duration::from_millis(100))
                .expect("the original signalling listener must survive refusal"),
        );

        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn secure_joiner_refuses_mint_role_switch_without_losing_pair() {
        let (minter_input, _) = direct_worker_input();
        let (minter, capability) = mint_loopback(minter_input).unwrap();
        let (joiner_input, _) = direct_worker_input();
        let mut joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        let attempt_id = joiner.attempt_id();

        assert!(matches!(
            joiner.activate_minter(),
            Err(DirectError::SecurelyConnected)
        ));

        assert_eq!(joiner.connection(), ConnectionState::SecureReady);
        assert_eq!(minter.connection(), ConnectionState::SecureReady);
        assert_eq!(joiner.attempt_id(), attempt_id);
        assert_eq!((joiner.local_seat(), joiner.peer_seat()), (1, 0));
        assert!(joiner.drain_events().contains(&WorkerEvent::SecureReady {
            attempt_id,
            local_seat: 1,
            peer_seat: 0,
            peer_muted: false,
        }));

        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn role_transition_clears_state_and_rejects_stale_role_commands() {
        let (input, _) = direct_worker_input();
        let mut worker = start_idle(input).unwrap();
        let first = worker.activate_minter().unwrap();
        let first_endpoint = first.endpoint();
        let first_attempt = worker.attempt_id();
        let first_role_id = worker.worker.as_ref().unwrap().state.role_id();
        let stale_control = worker.worker.as_ref().unwrap().control();

        worker.set_muted(true).unwrap();
        worker.push_samples(&pcm_frame(0)[..137]).unwrap();
        worker.worker.as_ref().unwrap().barrier().unwrap();
        assert!(worker.muted());

        worker.retire_role().unwrap();
        let idle_attempt = worker.attempt_id();
        assert!(idle_attempt > first_attempt);
        assert_eq!(worker.connection(), ConnectionState::Idle);
        assert_eq!(
            (worker.local_seat(), worker.peer_seat()),
            (NO_SEAT, NO_SEAT)
        );
        assert!(worker.muted());
        assert!(!worker.peer_muted());
        assert_eq!(worker.gaps(), 0);
        assert_eq!(worker.worker_error(), None);
        assert!(worker.drain_events().is_empty());
        assert!(
            std::net::TcpStream::connect_timeout(&first_endpoint, Duration::from_millis(100),)
                .is_err()
        );

        let second = worker.activate_minter().unwrap();
        assert!(worker.attempt_id() > idle_attempt);
        stale_control.fail(error(WorkerErrorCategory::Signalling));
        worker
            .worker
            .as_ref()
            .unwrap()
            .commands
            .send(Command::SetMuted {
                role_id: first_role_id,
                muted: false,
            })
            .unwrap();
        worker.worker.as_ref().unwrap().barrier().unwrap();

        assert_eq!(worker.connection(), ConnectionState::Waiting);
        assert_eq!(worker.worker_error(), None);
        assert!(worker.muted());
        let (joiner_input, _) = direct_worker_input();
        let joiner = join_loopback(joiner_input, &second.uri()).unwrap();
        wait_for(|| {
            worker.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        assert!(joiner.peer_muted());
        joiner.shutdown().value.unwrap();
        worker.shutdown().value.unwrap();
    }

    #[test]
    fn mute_set_during_automatic_minter_relisten_survives_role_transition() {
        let (input, _) = direct_worker_input();
        let mut worker = start_idle(input).unwrap();

        let capability = worker.activate_minter().unwrap();
        let (first_input, _) = direct_worker_input();
        let first = join_loopback(first_input, &capability.uri()).unwrap();
        wait_for(|| {
            worker.connection() == ConnectionState::SecureReady
                && first.connection() == ConnectionState::SecureReady
        });
        assert!(!first.peer_muted());
        let first_attempt = worker.attempt_id();

        first.shutdown().value.unwrap();
        wait_for(|| {
            worker.connection() == ConnectionState::Waiting && worker.attempt_id() > first_attempt
        });
        worker.set_muted(true).unwrap();
        assert!(worker.muted());
        assert!(!worker.peer_muted());

        let (replacement_input, _) = direct_worker_input();
        let replacement = join_loopback(replacement_input, &capability.uri()).unwrap();
        wait_for(|| {
            worker.connection() == ConnectionState::SecureReady
                && replacement.connection() == ConnectionState::SecureReady
        });
        assert!(replacement.peer_muted());
        replacement.shutdown().value.unwrap();

        worker.retire_role().unwrap();
        assert_eq!(worker.connection(), ConnectionState::Idle);
        assert!(worker.muted());
        assert!(!worker.peer_muted());

        let (minter_input, _) = direct_worker_input();
        let (minter, minter_capability) = mint_loopback(minter_input).unwrap();
        worker.activate_joiner(&minter_capability.uri()).unwrap();
        wait_for(|| {
            worker.connection() == ConnectionState::SecureReady
                && minter.connection() == ConnectionState::SecureReady
        });
        assert!(minter.peer_muted());

        worker.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn idle_worker_is_command_wakeable_and_shuts_down_with_no_sockets() {
        let (input, _) = direct_worker_input();
        let worker = start_idle(input).unwrap();
        let started = Instant::now();

        worker.set_muted(true).unwrap();
        worker.shutdown().value.unwrap();

        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn failed_join_transition_returns_to_idle_and_can_mint() {
        let (minter_input, _) = direct_worker_input();
        let (minter, capability) = mint_loopback(minter_input).unwrap();
        let uri = capability.uri();
        minter.shutdown().value.unwrap();
        let (input, _) = direct_worker_input();
        let mut worker = start_idle(input).unwrap();

        assert_eq!(worker.activate_joiner(&uri), Err(JoinError::Unreachable));
        assert_eq!(worker.connection(), ConnectionState::Idle);
        assert_eq!(
            (worker.local_seat(), worker.peer_seat()),
            (NO_SEAT, NO_SEAT)
        );
        assert_eq!(worker.worker_error(), None);
        assert!(worker.worker.as_ref().unwrap().local_addresses().is_empty());

        worker.activate_minter().unwrap();
        assert_eq!(worker.connection(), ConnectionState::Waiting);
        let started = Instant::now();
        worker.shutdown().value.unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn signalling_failure_is_reaped_before_recovering_to_idle() {
        let (input, _) = direct_worker_input();
        let mut worker = start_idle(input).unwrap();
        worker.activate_minter().unwrap();
        worker
            .signalling
            .as_ref()
            .unwrap()
            .inject(SignallingTestFailure::Accept);
        wait_for(|| worker.connection() == ConnectionState::Failed);

        assert_eq!(
            worker.retire_role(),
            Err(error(WorkerErrorCategory::Signalling))
        );
        assert_eq!(worker.connection(), ConnectionState::Idle);
        assert_eq!(worker.worker_error(), None);
        worker.activate_minter().unwrap();
        worker.shutdown().value.unwrap();
    }

    #[test]
    fn conditional_retire_transport_failure_cleans_up_active_minter() {
        let (input, _) = direct_worker_input();
        let (mut minter, capability) = mint_loopback(input).unwrap();
        let endpoint = capability.endpoint();
        let worker_error = error(WorkerErrorCategory::Io);
        assert_eq!(minter.connection(), ConnectionState::Waiting);

        minter.worker.as_ref().unwrap().trigger_fatal_io().unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::Failed
                && minter.worker.as_ref().unwrap().thread_finished()
        });

        assert_eq!(
            minter.activate_joiner(&capability.uri()),
            Err(JoinError::Setup)
        );
        assert!(minter.signalling.is_none());
        assert!(minter.capability.is_none());
        assert!(
            std::net::TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err(),
            "failed role switch left the old minter listener live"
        );
        let started = Instant::now();
        assert_eq!(minter.shutdown().value, Err(worker_error));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn failed_teardown_send_retires_to_reusable_idle() {
        let trace = Trace::default();
        let (input, _) = direct_worker_input();
        let (mut minter, capability) = mint_traced(input, trace.clone());
        let (joiner_input, _) = direct_worker_input();
        let joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        trace.fail_next_send(is_close_notify, Errno::ACCESS);

        assert_eq!(minter.retire_role(), Ok(()));
        assert!(!trace.send_errors_pending());
        assert_eq!(minter.worker.as_ref().unwrap().send_failures(), 1);
        minter.worker.as_ref().unwrap().barrier().unwrap();
        assert_eq!(minter.connection(), ConnectionState::Idle);
        assert_eq!(minter.worker_error(), None);
        assert!(!minter.worker.as_ref().unwrap().thread_finished());
        assert!(minter.worker.as_ref().unwrap().local_addresses().is_empty());
        assert!(minter.drain_events().is_empty());

        minter.activate_minter().unwrap();
        assert_eq!(minter.connection(), ConnectionState::Waiting);

        let _ = joiner.shutdown();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn link_file_read_is_bounded_utf8_and_does_not_trim_whitespace() {
        let path =
            std::env::temp_dir().join(format!("resonance-direct-link-read-{}", std::process::id()));
        let (minter_input, _) = direct_worker_input();
        let (minter, capability) = mint_loopback(minter_input).unwrap();

        fs::write(&path, format!("{}\n", capability.uri())).unwrap();
        let (input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback_file(input, &path),
            Err(JoinError::InvalidCapability)
        ));

        fs::write(&path, vec![b'x'; MAX_URI_LEN + 1]).unwrap();
        let (input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback_file(input, &path),
            Err(JoinError::InvalidCapability)
        ));

        fs::write(&path, [0xff]).unwrap();
        let (input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback_file(input, &path),
            Err(JoinError::InvalidCapability)
        ));

        fs::remove_file(&path).unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn addresses_rank_default_route_then_private_then_the_rest_and_cap_at_eight() {
        let ip = |text: &str| text.parse::<Ipv4Addr>().unwrap();
        let found = [
            "127.0.0.1",
            "100.121.91.31",
            "192.168.139.3",
            "10.0.0.7",
            "192.168.0.128",
            "10.0.0.7",
            "8.8.4.4",
        ]
        .map(ip)
        .to_vec();

        assert_eq!(
            rank_addresses(found.clone(), Some(ip("192.168.0.128"))),
            [
                "192.168.0.128",
                "10.0.0.7",
                "192.168.139.3",
                "8.8.4.4",
                "100.121.91.31",
            ]
            .map(ip)
        );
        assert_eq!(rank_addresses(found, None)[0], ip("10.0.0.7"));
        assert_eq!(
            rank_addresses(vec![Ipv4Addr::LOCALHOST], None),
            [Ipv4Addr::LOCALHOST]
        );
        let many = (1..=12).map(|last| Ipv4Addr::new(10, 0, 0, last)).collect();
        assert_eq!(rank_addresses(many, None).len(), MAX_HOSTS);
    }

    #[test]
    fn binding_keeps_the_ranked_order() {
        let ranked = [Ipv4Addr::new(10, 0, 0, 9), Ipv4Addr::new(10, 0, 0, 2)];

        assert_eq!(normalise_addresses(&ranked), Ok(ranked.to_vec()));
    }

    #[test]
    fn discovery_address_filter_excludes_non_host_ipv4_classes() {
        let interface = |ip, netmask, prefixlen, broadcast| Ifv4Addr {
            ip,
            netmask,
            prefixlen,
            broadcast,
        };
        assert!(usable_interface_ipv4(&interface(
            "192.168.1.2".parse().unwrap(),
            "255.255.255.0".parse().unwrap(),
            24,
            Some("192.168.1.255".parse().unwrap()),
        )));
        assert!(usable_interface_ipv4(&interface(
            "10.0.0.1".parse().unwrap(),
            "255.255.255.255".parse().unwrap(),
            32,
            None,
        )));
        for address in [
            interface(
                "192.168.1.0".parse().unwrap(),
                "255.255.255.0".parse().unwrap(),
                24,
                Some("192.168.1.255".parse().unwrap()),
            ),
            interface(
                "192.168.1.255".parse().unwrap(),
                "255.255.255.0".parse().unwrap(),
                24,
                Some("192.168.1.255".parse().unwrap()),
            ),
            interface(Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED, 0, None),
            interface("239.1.2.3".parse().unwrap(), Ipv4Addr::UNSPECIFIED, 0, None),
            interface(
                "169.254.1.2".parse().unwrap(),
                Ipv4Addr::UNSPECIFIED,
                0,
                None,
            ),
        ] {
            assert!(!usable_interface_ipv4(&address));
        }
    }

    #[test]
    fn minter_omits_an_unbindable_address_when_loopback_can_bind_both_sockets() {
        let (mut input, _) = direct_worker_input();
        input.local_addresses = vec!["192.0.2.1".parse().unwrap(), Ipv4Addr::LOCALHOST].into();

        let (minter, capability) = mint_loopback(input).unwrap();

        assert_eq!(capability.capability.endpoints().len(), 1);
        assert_eq!(
            *capability.capability.endpoints()[0].ip(),
            Ipv4Addr::LOCALHOST
        );
        let worker_addresses = minter.worker.as_ref().unwrap().local_addresses();
        assert_eq!(worker_addresses.len(), 1);
        assert_eq!(worker_addresses[0].ip(), Ipv4Addr::LOCALHOST);
        minter.shutdown().value.unwrap();
    }

    #[tokio::test]
    async fn signalling_listeners_share_the_open_connection_limit() {
        let first_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let second_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let first_endpoint = first_listener.local_addr().unwrap();
        let second_endpoint = second_listener.local_addr().unwrap();
        let capability = Capability::mint_test([first_endpoint, second_endpoint].map(|address| {
            let SocketAddr::V4(address) = address else {
                panic!("IPv4 expected")
            };
            address
        }))
        .unwrap();
        let (commands, _command_receiver) = unbounded_channel();
        let control = WorkerControl {
            role_id: 0,
            commands,
        };
        let (cancel, cancelled) = oneshot::channel();
        let (_failure_sender, failures) = unbounded_channel();
        let signalling = tokio::spawn(run_signalling(
            vec![first_listener, second_listener],
            capability,
            Admission::new(),
            control,
            cancelled,
            failures,
        ));

        let mut held = Vec::new();
        for _ in 0..8 {
            held.push(TcpStream::connect(first_endpoint).await.unwrap());
        }
        let mut ninth = TcpStream::connect(second_endpoint).await.unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_millis(200), ninth.read(&mut byte))
                .await
                .expect("ninth connection remained open past the shared limit")
                .unwrap(),
            0
        );

        cancel.send(()).unwrap();
        signalling.await.unwrap().unwrap();
        assert_eq!(held.len(), 8);
    }

    #[test]
    fn minter_fails_setup_with_its_bind_diagnostics_when_no_address_can_bind() {
        let address: Ipv4Addr = "192.0.2.1".parse().unwrap();
        let (mut input, _) = direct_worker_input();
        input.local_addresses = vec![address].into();

        let Err(Diagnosed { value, diagnostics }) = prepare_mint(input) else {
            panic!("a non-local address must fail setup")
        };

        assert_eq!(value, DirectError::Configuration);
        assert_eq!(
            unstamped(&diagnostics),
            [
                Diagnostic::Addresses(vec![address]),
                Diagnostic::BindFailed {
                    address,
                    socket: SocketKind::Udp,
                    errno: Some(Errno::ADDRNOTAVAIL.raw_os_error()),
                },
            ]
        );
    }

    #[test]
    fn join_that_cannot_bind_records_its_target_endpoints_and_bind_diagnostics() {
        let address: Ipv4Addr = "192.0.2.1".parse().unwrap();
        let capability =
            Capability::mint_test([SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9)]).unwrap();
        let (mut input, _) = direct_worker_input();
        input.local_addresses = vec![address].into();

        let Err(Diagnosed { value, diagnostics }) = join(input, &capability.to_uri()) else {
            panic!("a join without a bindable address must fail")
        };

        assert_eq!(value, JoinError::Setup);
        assert_eq!(
            unstamped(&diagnostics),
            [
                Diagnostic::JoinStarted(capability.endpoints().to_vec()),
                Diagnostic::Addresses(vec![address]),
                Diagnostic::BindFailed {
                    address,
                    socket: SocketKind::Udp,
                    errno: Some(Errno::ADDRNOTAVAIL.raw_os_error()),
                },
                Diagnostic::WorkerExit(WorkerExit::Shutdown),
            ]
        );
    }

    #[test]
    fn join_to_refused_endpoints_returns_unreachable_with_its_endpoint_outcomes() {
        let listeners = [(); 2].map(|()| StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let capability = Capability::mint_test(listeners.iter().map(|listener| {
            let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
                panic!("IPv4 expected")
            };
            endpoint
        }))
        .unwrap();
        drop(listeners);
        let (input, _) = direct_worker_input();

        let Err(Diagnosed { value, diagnostics }) = join(input, &capability.to_uri()) else {
            panic!("a refused join must fail")
        };

        assert_eq!(value, JoinError::Unreachable);
        let diagnostics = unstamped(&diagnostics);
        assert_eq!(
            diagnostics.last(),
            Some(&Diagnostic::WorkerExit(WorkerExit::Shutdown))
        );
        let diagnostics: Vec<_> = diagnostics
            .into_iter()
            .filter(|diagnostic| {
                !matches!(
                    diagnostic,
                    Diagnostic::LocalCandidates { .. } | Diagnostic::WorkerExit(_)
                )
            })
            .collect();
        let endpoints = capability.endpoints();
        assert_eq!(
            diagnostics[..2],
            [
                Diagnostic::JoinStarted(endpoints.to_vec()),
                Diagnostic::Addresses(vec![Ipv4Addr::LOCALHOST]),
            ]
        );
        let outcomes = &diagnostics[2..diagnostics.len() - 1];
        assert_eq!(outcomes.len(), endpoints.len());
        for endpoint in endpoints {
            assert!(outcomes.contains(&Diagnostic::JoinEndpoint {
                endpoint: *endpoint,
                outcome: EndpointOutcome::Refused,
            }));
        }
        assert_eq!(
            diagnostics.last(),
            Some(&Diagnostic::BootstrapResult(BootstrapResult::Unreachable))
        );
    }

    #[test]
    fn local_candidate_bound_is_applied_after_sorting_and_deduplication() {
        let (mut oversized, _) = direct_worker_input();
        oversized.local_addresses = (1..=9)
            .map(|last| Ipv4Addr::new(10, 0, 0, last))
            .collect::<Vec<_>>()
            .into();
        assert!(matches!(
            prepare_mint_loopback(oversized),
            Err(DirectError::Configuration)
        ));

        let (mut duplicates, _) = direct_worker_input();
        duplicates.local_addresses = vec![Ipv4Addr::LOCALHOST; 17].into();
        let (prepared, capability) = prepare_mint(duplicates).unwrap();
        assert_eq!(capability.capability.endpoints().len(), 1);
        drop(prepared);
    }

    #[test]
    fn joiner_fails_at_its_readiness_deadline_when_the_answer_route_is_unavailable() {
        let mut joiner = spawn_worker(Role::Joiner);
        let (capability, server) = spawn_authenticated_answer_server(AnswerFixture::Unavailable);
        let timeout = Duration::from_millis(50);
        let secret = capability.to_uri();
        let bootstrap = BootstrapJoiner::with_reservation_timeout(capability, timeout);
        let started = Instant::now();

        bootstrap_and_apply_answer_with(&joiner.handle, bootstrap)
            .value
            .unwrap();
        let minter = server.join().unwrap();
        assert_eq!(
            minter.handle.shutdown().unwrap_err(),
            error(WorkerErrorCategory::Engine)
        );
        joiner.handle.push_samples(&pcm_frame(0)).unwrap();
        wait_for(|| joiner.handle.connection() == ConnectionState::Failed);

        assert!(started.elapsed() >= timeout);
        assert!(!joiner.handle.thread_finished());
        let worker_error = joiner.handle.worker_error().unwrap();
        assert_eq!(worker_error, error(WorkerErrorCategory::Timeout));
        for diagnostic in [format!("{worker_error:?}"), worker_error.to_string()] {
            assert!(diagnostic.len() < 96);
            assert!(!diagnostic.contains(&secret));
            assert!(!diagnostic.contains("candidate"));
            assert!(!diagnostic.contains("fingerprint"));
        }
        let events = joiner.handle.drain_events();
        assert!(events.iter().all(|event| !matches!(
            event,
            WorkerEvent::SecureReady { .. } | WorkerEvent::PeerMuted { .. }
        )));
        assert!(joiner.playout.as_ref().unwrap().is_empty());
        assert_eq!(
            joiner.handle.shutdown().unwrap_err(),
            error(WorkerErrorCategory::Timeout)
        );
    }

    #[test]
    fn matching_capability_handles_reach_secure_ready_and_render_reference_opus() {
        let (minter_input, mut minter_playout) = direct_worker_input();
        let (minter, capability) = mint_loopback(minter_input).unwrap();
        let (joiner_input, _) = direct_worker_input();
        let mut joiner = join_loopback(joiner_input, &capability.uri()).unwrap();

        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        let frame = pcm_frame(0);
        let expected = expected_ahead(&frame);
        joiner.push_samples(&frame).unwrap();
        joiner.finish().unwrap();
        wait_for(|| minter_playout.occupied_len() == expected.len());

        assert_eq!(
            std::iter::from_fn(|| minter_playout.try_pop()).collect::<Vec<_>>(),
            expected
        );
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    fn bootstrap_offer(capability: Capability, offer: String) -> JoinOutcome {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap()
            .block_on(BootstrapJoiner::new(capability).offer(offer))
            .value
            .unwrap()
    }

    #[derive(Clone, Copy)]
    enum AnswerFixture {
        Malformed,
        Unsupported,
        Valid,
        Impostor,
        Unavailable,
    }

    fn spawn_authenticated_answer_server(
        answer_fixture: AnswerFixture,
    ) -> (Capability, JoinHandle<Fixture>) {
        let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
            panic!("IPv4 expected")
        };
        let minter = spawn_worker(Role::Minter);
        let capability = match answer_fixture {
            AnswerFixture::Impostor => Capability::mint_test([endpoint]),
            _ => Ok(minter.handle.mint([endpoint]).unwrap()),
        }
        .unwrap();
        let server_capability = capability.clone();
        let server = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .unwrap();
            let outcome = runtime.block_on(async {
                let listener = TcpListener::from_std(listener).unwrap();
                let server = BootstrapServer::new(listener, server_capability, Admission::new());
                let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                    panic!("connection expected")
                };
                connection
                    .handle(|offer, _| {
                        let answer = match answer_fixture {
                            AnswerFixture::Malformed => "not SDP".to_owned(),
                            AnswerFixture::Unsupported => minter
                                .handle
                                .accept_offer(offer)
                                .unwrap()
                                .replace("a=sendrecv", "a=sendonly"),
                            AnswerFixture::Valid | AnswerFixture::Impostor => {
                                minter.handle.accept_offer(offer).unwrap()
                            }
                            AnswerFixture::Unavailable => {
                                let answer = minter.handle.accept_offer(offer).unwrap();
                                minter
                                    .handle
                                    .control()
                                    .fail(error(WorkerErrorCategory::Engine));
                                wait_for(|| minter.handle.connection() == ConnectionState::Failed);
                                answer
                            }
                        };
                        async move { Ok(answer) }
                    })
                    .await
                    .unwrap()
            });
            assert!(matches!(outcome, MinterOutcome::Answered(_)));
            minter
        });
        (capability, server)
    }

    #[test]
    fn wrong_secret_creates_no_minter_engine_then_the_minted_link_succeeds() {
        let trace = Trace::default();
        let (minter_input, _) = direct_worker_input();
        let (minter, capability) = mint_traced(minter_input, trace.clone());
        let endpoint = capability.capability.endpoints()[0];
        let wrong = Capability::mint_test([endpoint]).unwrap();
        let (wrong_input, _) = direct_worker_input();

        assert!(matches!(
            join_loopback(wrong_input, &wrong.to_uri()),
            Err(JoinError::Setup)
        ));
        assert!(!trace.entries().contains(&RouteTrace::EngineConstructed));

        let malformed = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap()
            .block_on(
                BootstrapJoiner::new(capability.capability.clone()).offer("not SDP".to_owned()),
            )
            .value
            .unwrap();
        assert!(matches!(
            malformed,
            JoinOutcome::Rejected(RejectReason::MalformedSdp)
        ));
        assert!(!trace.entries().contains(&RouteTrace::EngineConstructed));

        let offerer = spawn_worker(Role::Joiner);
        let unsupported = offerer
            .handle
            .create_offer()
            .unwrap()
            .replace("a=sendrecv", "a=sendonly");
        offerer.handle.shutdown().unwrap();
        let unsupported = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap()
            .block_on(BootstrapJoiner::new(capability.capability.clone()).offer(unsupported))
            .value
            .unwrap();
        assert!(matches!(
            unsupported,
            JoinOutcome::Rejected(RejectReason::UnsupportedSdp)
        ));
        assert!(!trace.entries().contains(&RouteTrace::EngineConstructed));

        let (correct_input, _) = direct_worker_input();
        let correct = join_loopback(correct_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && correct.connection() == ConnectionState::SecureReady
        });
        assert_eq!(
            trace
                .entries()
                .iter()
                .filter(|entry| matches!(entry, RouteTrace::EngineConstructed))
                .count(),
            1
        );
        correct.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn secure_ready_waits_for_reservation_attachment_before_publication() {
        let (input, _) = direct_worker_input();
        let worker = start_dormant_traced(input.into_worker(), Trace::default()).unwrap();
        let control = worker.control();
        let admission = Admission::new();
        let reservation = test_reservation(&admission, Instant::now(), Duration::from_secs(1));
        let lease = reservation.lease();
        let joiner = spawn_worker(Role::Joiner);
        let offer = joiner.handle.create_offer().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let attempt = runtime
            .block_on(control.accept_direct_offer(lease, offer))
            .unwrap();
        let identity = attempt.identity;

        joiner.handle.accept_answer(attempt.answer).unwrap();
        wait_for(|| joiner.handle.connection() == ConnectionState::SecureReady);
        thread::sleep(Duration::from_millis(20));

        assert_eq!(worker.connection(), ConnectionState::Waiting);

        runtime.block_on(control.attach_reservation(identity, reservation));
        wait_for(|| worker.connection() == ConnectionState::SecureReady);

        joiner.handle.shutdown().unwrap();
        worker.shutdown().unwrap();
    }

    #[test]
    fn committed_short_lease_stays_occupied_past_its_former_deadline() {
        let (input, _) = direct_worker_input();
        let worker = start_dormant_traced(input.into_worker(), Trace::default()).unwrap();
        let control = worker.control();
        let admission = Admission::new();
        let reservation = test_reservation(&admission, Instant::now(), Duration::from_millis(500));
        let lease = reservation.lease();
        let joiner = spawn_worker(Role::Joiner);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let attempt = runtime
            .block_on(control.accept_direct_offer(lease, joiner.handle.create_offer().unwrap()))
            .unwrap();
        let identity = attempt.identity;
        joiner.handle.accept_answer(attempt.answer).unwrap();
        runtime.block_on(control.attach_reservation(identity, reservation));
        wait_ready(&worker, &joiner.handle);
        assert!(Instant::now() < lease.deadline());

        thread::sleep(
            lease.deadline().saturating_duration_since(Instant::now()) + Duration::from_millis(20),
        );
        runtime.block_on(control.retire(identity));

        assert_eq!(worker.connection(), ConnectionState::SecureReady);
        assert_eq!(joiner.handle.connection(), ConnectionState::SecureReady);
        let third = runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
                panic!("IPv4 expected")
            };
            let capability = Capability::mint_test([endpoint]).unwrap();
            let server = BootstrapServer::new(listener, capability.clone(), admission);
            let server_task = async {
                let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                    panic!("connection expected")
                };
                connection
                    .handle(|_, _| async { Ok("unused".to_owned()) })
                    .await
                    .unwrap()
            };
            let third = BootstrapJoiner::new(capability);
            let (server_outcome, joiner_outcome) =
                tokio::join!(server_task, third.offer("third offer".to_owned()));
            assert!(matches!(server_outcome, MinterOutcome::Full));
            joiner_outcome.value.unwrap()
        });
        assert!(matches!(third, JoinOutcome::Full));

        joiner.handle.shutdown().unwrap();
        worker.shutdown().unwrap();
    }

    #[test]
    fn expired_unattached_reservation_ignores_close_notify_route_loss_and_reopens() {
        let started = Instant::now();
        let trace = Trace::default();
        let (input, _) = direct_worker_input();
        let mut worker = start_dormant_traced(input.into_worker(), trace.clone()).unwrap();
        let control = worker.control();
        let admission = Admission::new();
        let reservation = test_reservation(&admission, Instant::now(), Duration::from_millis(500));
        let lease = reservation.lease();
        let joiner = spawn_worker(Role::Joiner);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let attempt = runtime
            .block_on(control.accept_direct_offer(lease, joiner.handle.create_offer().unwrap()))
            .unwrap();
        joiner.handle.accept_answer(attempt.answer).unwrap();
        while joiner.handle.connection() != ConnectionState::SecureReady {
            assert!(
                Instant::now() < lease.deadline(),
                "negotiation missed lease"
            );
            thread::sleep(Duration::from_millis(1));
        }
        worker.barrier().unwrap();
        assert!(Instant::now() < lease.deadline());
        assert_eq!(worker.connection(), ConnectionState::Waiting);
        trace.fail_next_send(is_close_notify, Errno::NETUNREACH);

        let retirement_deadline = lease.deadline() + Duration::from_millis(200);
        while worker.attempt_id() == 0 {
            assert!(
                Instant::now() < retirement_deadline,
                "reservation retirement missed local deadline"
            );
            thread::sleep(Duration::from_millis(1));
        }
        worker.barrier().unwrap();

        assert!(!trace.send_errors_pending());
        assert_eq!(worker.attempt_id(), 1);
        assert_eq!(worker.connection(), ConnectionState::Waiting);
        assert_eq!(worker.worker_error(), None);
        assert_eq!(
            worker.drain_events(),
            [WorkerEvent::Waiting { attempt_id: 1 }]
        );
        assert!(trace.entries().iter().any(|entry| matches!(
            entry,
            RouteTrace::Transmit {
                close_notify: true,
                ..
            }
        )));
        assert_eq!(
            trace
                .entries()
                .iter()
                .filter(|entry| matches!(entry, RouteTrace::EngineConstructed))
                .count(),
            1
        );

        drop(reservation);
        let replacement = test_reservation(&admission, Instant::now(), Duration::from_millis(100));
        drop(replacement);

        let cleanup_started = Instant::now();
        joiner.handle.shutdown().unwrap();
        worker.shutdown().unwrap();
        assert!(cleanup_started.elapsed() < Duration::from_millis(400));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn consumed_one_session_failure_stays_full_and_cannot_replace_its_attempt() {
        let trace = Trace::default();
        let (minter_input, _) = direct_worker_input();
        let (mut minter, capability) = mint_one_session_traced(minter_input, trace.clone());
        let endpoint = capability.endpoint();
        let (joiner_input, _) = direct_worker_input();
        let joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        minter.drain_events();
        let control = minter.worker.as_ref().unwrap().control();
        let worker_error = error(WorkerErrorCategory::Engine);

        control.fail(worker_error);
        wait_for(|| minter.connection() == ConnectionState::Failed);
        assert_eq!(
            minter.drain_events(),
            [WorkerEvent::Failed {
                attempt_id: 0,
                error: worker_error,
            }]
        );

        let (second_input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback(second_input, &capability.uri()),
            Err(JoinError::Full)
        ));

        let admission = Admission::new();
        let reservation = test_reservation(&admission, Instant::now(), Duration::from_secs(1));
        let probe = spawn_worker(Role::Joiner);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(control.accept_direct_offer(
                reservation.lease(),
                probe.handle.create_offer().unwrap(),
            )),
            Err(RejectReason::LocalSetup)
        ));
        drop(reservation);
        assert_eq!(
            minter.worker.as_mut().unwrap().replace_attempt(),
            Err(worker_error)
        );

        assert_eq!(minter.connection(), ConnectionState::Failed);
        assert_eq!(minter.attempt_id(), 0);
        assert!(minter.drain_events().is_empty());
        assert_eq!(
            trace
                .entries()
                .iter()
                .filter(|entry| matches!(entry, RouteTrace::EngineConstructed))
                .count(),
            1
        );

        probe.handle.shutdown().unwrap();
        joiner.shutdown().value.unwrap();
        assert_eq!(minter.shutdown().value.unwrap_err(), worker_error);
        assert!(
            std::net::TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err()
        );
    }

    #[test]
    fn consumed_one_session_fatal_io_stays_full_until_handle_shutdown() {
        let trace = Trace::default();
        let (minter_input, _) = direct_worker_input();
        let (mut minter, capability) = mint_one_session_traced(minter_input, trace.clone());
        let endpoint = capability.endpoint();
        let (joiner_input, _) = direct_worker_input();
        let joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        minter.drain_events();
        let worker_error = error(WorkerErrorCategory::Io);

        minter.worker.as_ref().unwrap().trigger_fatal_io().unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::Failed
                && minter.worker.as_ref().unwrap().thread_finished()
        });
        assert_eq!(
            minter.drain_events(),
            [WorkerEvent::Failed {
                attempt_id: 0,
                error: worker_error,
            }]
        );

        let (second_input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback(second_input, &capability.uri()),
            Err(JoinError::Full)
        ));
        assert_eq!(minter.attempt_id(), 0);
        assert!(minter.drain_events().is_empty());
        assert_eq!(
            trace
                .entries()
                .iter()
                .filter(|entry| matches!(entry, RouteTrace::EngineConstructed))
                .count(),
            1
        );

        joiner.shutdown().value.unwrap();
        assert_eq!(minter.shutdown().value.unwrap_err(), worker_error);
        assert!(
            std::net::TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err()
        );
    }

    #[test]
    fn pre_ready_one_session_failure_reopens_for_its_first_committed_session() {
        let (minter_input, _) = direct_worker_input();
        let (prepared, capability) = prepare_mint_loopback(minter_input).unwrap();
        let mut minter = prepared.activate_one_session().unwrap();
        let worker_error = error(WorkerErrorCategory::Engine);
        minter.worker.as_ref().unwrap().control().fail(worker_error);
        wait_for(|| minter.connection() == ConnectionState::Failed);
        minter.drain_events();

        let (joiner_input, _) = direct_worker_input();
        let joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });

        assert_eq!(minter.attempt_id(), 1);
        assert!(
            minter
                .drain_events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::SecureReady { attempt_id: 1, .. }))
        );
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn reusable_worker_failure_releases_its_owned_occupancy() {
        let (input, _) = direct_worker_input();
        let worker = start_dormant_traced(input.into_worker(), Trace::default()).unwrap();
        let control = worker.control();
        let admission = Admission::new();
        let reservation = test_reservation(&admission, Instant::now(), Duration::from_secs(1));
        let joiner = spawn_worker(Role::Joiner);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let attempt =
            runtime
                .block_on(control.accept_direct_offer(
                    reservation.lease(),
                    joiner.handle.create_offer().unwrap(),
                ))
                .unwrap();
        let identity = attempt.identity;
        joiner.handle.accept_answer(attempt.answer).unwrap();
        runtime.block_on(control.attach_reservation(identity, reservation));
        wait_for(|| worker.connection() == ConnectionState::SecureReady);

        control.fail(error(WorkerErrorCategory::Engine));
        wait_for(|| worker.connection() == ConnectionState::Failed);
        let replacement = test_reservation(&admission, Instant::now(), Duration::from_millis(100));

        drop(replacement);
        joiner.handle.shutdown().unwrap();
        assert_eq!(
            worker.shutdown().unwrap_err().category,
            WorkerErrorCategory::Engine
        );
    }

    #[test]
    fn reusable_worker_failure_reopens_for_a_replacement_session() {
        let (minter_input, _) = direct_worker_input();
        let (mut minter, capability) = mint_loopback(minter_input).unwrap();
        let (first_input, _) = direct_worker_input();
        let first = join_loopback(first_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && first.connection() == ConnectionState::SecureReady
        });
        minter.drain_events();

        minter
            .worker
            .as_ref()
            .unwrap()
            .control()
            .fail(error(WorkerErrorCategory::Engine));
        wait_for(|| minter.connection() == ConnectionState::Failed);
        minter.drain_events();

        let (replacement_input, _) = direct_worker_input();
        let replacement = join_loopback(replacement_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && replacement.connection() == ConnectionState::SecureReady
        });

        assert_eq!(minter.attempt_id(), 1);
        assert!(
            minter
                .drain_events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::SecureReady { attempt_id: 1, .. }))
        );
        first.shutdown().value.unwrap();
        replacement.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn reservation_is_busy_until_secure_ready_then_full_and_reopens_after_teardown() {
        let (minter_input, _) = direct_worker_input();
        let (mut minter, capability) = mint_loopback(minter_input).unwrap();
        let first = spawn_worker(Role::Joiner);
        let offer = first.handle.create_offer().unwrap();
        let JoinOutcome::Answer(answer) = bootstrap_offer(capability.capability.clone(), offer)
        else {
            panic!("answer expected")
        };
        let (answer, _) = answer.into_parts();

        let (busy_input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback(busy_input, &capability.uri()),
            Err(JoinError::Busy)
        ));
        first.handle.accept_answer(answer).unwrap();
        wait_for(|| {
            first.handle.connection() == ConnectionState::SecureReady
                && minter.connection() == ConnectionState::SecureReady
        });

        let (full_input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback(full_input, &capability.uri()),
            Err(JoinError::Full)
        ));
        minter.drain_events();

        let secure_attempt = minter.attempt_id();
        first.handle.shutdown().unwrap();
        wait_for(|| minter.connection() == ConnectionState::Waiting);
        assert!(minter.attempt_id() > secure_attempt);
        assert!(minter.attempt_reached_secure(secure_attempt));
        assert!(!minter.attempt_reached_secure(minter.attempt_id()));
        assert_eq!(minter.peer_address(), None);
        assert_eq!(
            minter.drain_events(),
            [
                WorkerEvent::Closed { attempt_id: 0 },
                WorkerEvent::Waiting { attempt_id: 1 },
            ]
        );
        let (replacement_input, _) = direct_worker_input();
        let replacement = join_loopback(replacement_input, &capability.uri()).unwrap();
        wait_for(|| {
            replacement.connection() == ConnectionState::SecureReady
                && minter.connection() == ConnectionState::SecureReady
        });
        replacement.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn armed_one_session_minter_retains_occupancy_after_clean_peer_close() {
        let (minter_input, _) = direct_worker_input();
        let (prepared, capability) = prepare_mint_loopback(minter_input).unwrap();
        let mut minter = prepared.activate_one_session().unwrap();
        let (joiner_input, _) = direct_worker_input();
        let joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        minter.drain_events();
        assert_eq!(
            minter.worker.as_mut().unwrap().replace_attempt(),
            Err(error(WorkerErrorCategory::Protocol))
        );
        assert_eq!(minter.connection(), ConnectionState::SecureReady);
        assert_eq!(minter.attempt_id(), 0);
        assert!(minter.drain_events().is_empty());

        joiner.shutdown().value.unwrap();
        wait_for(|| minter.connection() == ConnectionState::Closed);

        assert_eq!(
            minter.drain_events(),
            [WorkerEvent::Closed { attempt_id: 0 }]
        );
        assert_eq!(
            minter.worker.as_mut().unwrap().replace_attempt(),
            Err(error(WorkerErrorCategory::Protocol))
        );
        assert_eq!(minter.connection(), ConnectionState::Closed);
        assert_eq!(minter.attempt_id(), 0);
        assert!(minter.drain_events().is_empty());
        let (replacement_input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback(replacement_input, &capability.uri()),
            Err(JoinError::Full)
        ));
        assert_eq!(minter.connection(), ConnectionState::Closed);
        assert!(minter.drain_events().is_empty());
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn clean_minter_close_leaves_the_joiner_closed_without_failure() {
        let (minter_input, _) = direct_worker_input();
        let (minter, capability) = mint_loopback(minter_input).unwrap();
        let (joiner_input, _) = direct_worker_input();
        let mut joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        joiner.drain_events();

        minter.shutdown().value.unwrap();
        wait_for(|| joiner.connection() == ConnectionState::Closed);

        assert_eq!(joiner.worker_error(), None);
        assert_eq!(
            joiner.drain_events(),
            [WorkerEvent::Closed { attempt_id: 0 }]
        );
        joiner.shutdown().value.unwrap();
    }

    #[test]
    fn queued_capture_mute_and_finish_survive_clean_close_and_replacement() {
        let mut joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        joiner.handle.drain_events();

        minter.handle.shutdown().unwrap();
        wait_for(|| joiner.handle.connection() == ConnectionState::Closed);
        joiner.handle.drain_events();

        for signalling_error in [
            joiner.handle.create_offer().unwrap_err(),
            joiner.handle.accept_offer("unused".to_owned()).unwrap_err(),
            joiner
                .handle
                .accept_answer("unused".to_owned())
                .unwrap_err(),
        ] {
            assert_eq!(signalling_error.category, WorkerErrorCategory::Protocol);
        }
        let control = joiner.handle.control();
        let admission = Admission::new();
        let reservation = test_reservation(&admission, Instant::now(), Duration::from_secs(1));
        let stale = DirectAttemptIdentity {
            lease: reservation.lease(),
            attempt_id: joiner.handle.attempt_id() + 1,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(control.accept_direct_offer(stale.lease, "unused".to_owned())),
            Err(RejectReason::LocalSetup)
        ));
        runtime.block_on(control.attach_reservation(stale, reservation));
        runtime.block_on(control.retire(stale));
        assert_eq!(joiner.handle.connection(), ConnectionState::Closed);
        assert_eq!(joiner.handle.worker_error(), None);

        joiner.handle.push_samples(&pcm_frame(0)).unwrap();
        joiner.handle.set_muted(true).unwrap();
        joiner.handle.finish().unwrap();
        joiner.handle.barrier().unwrap();

        assert_eq!(joiner.handle.connection(), ConnectionState::Closed);
        assert_eq!(joiner.handle.worker_error(), None);
        assert!(joiner.handle.muted());
        assert!(joiner.handle.drain_events().is_empty());

        joiner.handle.replace_attempt().unwrap();

        assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);
        assert_eq!(joiner.handle.worker_error(), None);
        assert_eq!(
            joiner.handle.drain_events(),
            [WorkerEvent::Waiting { attempt_id: 1 }]
        );
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        assert!(minter.handle.peer_muted());
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn external_failure_deliberately_fails_a_closed_worker() {
        let mut joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        minter.handle.shutdown().unwrap();
        wait_for(|| joiner.handle.connection() == ConnectionState::Closed);
        joiner.handle.drain_events();
        let worker_error = error(WorkerErrorCategory::Signalling);

        joiner.handle.control().fail(worker_error);
        wait_for(|| joiner.handle.connection() == ConnectionState::Failed);

        assert_eq!(joiner.handle.worker_error(), Some(worker_error));
        assert_eq!(
            joiner.handle.drain_events(),
            [WorkerEvent::Failed {
                attempt_id: 0,
                error: worker_error,
            }]
        );
        assert_eq!(joiner.handle.shutdown().unwrap_err(), worker_error);
    }

    #[test]
    fn lossless_capture_push_reports_bounded_acceptance_without_overflow() {
        let (capture, mut captured) = HeapRb::<f32>::new(2).split();
        let (_event_producer, events) = HeapRb::<WorkerEvent>::new(1).split();
        let (commands, mut received) = unbounded_channel();
        let outbound_overflows = Arc::new(AtomicU64::new(0));
        let state = Arc::new(PublishedState::new());
        state.reset_role(0, 0, Some(Role::Joiner));
        state
            .connection
            .store(ConnectionState::SecureReady as u8, Ordering::Release);
        state.publish_capture_admission(0);
        let mut handle = Handle {
            capture,
            commands,
            events,
            diagnostics: HeapRb::<Stamped>::new(1).split().1,
            state,
            one_session_occupancy: Arc::new(Mutex::new(None)),
            outbound_overflows: outbound_overflows.clone(),
            playout_overflows: Arc::new(AtomicU64::new(0)),
            address_source: vec![Ipv4Addr::LOCALHOST].into(),
            default_route: None,
            local_addresses: vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1).into()],
            identity: None,
            public: None,
            stun_servers: Vec::new(),
            capture_finished: false,
            thread: None,
        };
        let samples = [0.0, 1.0, 2.0, 3.0, 4.0];
        let mut accepted = 0;
        let mut actual = Vec::new();

        while accepted < samples.len() {
            accepted += handle.push_samples_lossless(&samples[accepted..]).unwrap();
            actual.extend(std::iter::from_fn(|| captured.try_pop()));
        }
        handle.finish().unwrap();

        assert_eq!(actual, samples);
        assert_eq!(outbound_overflows.load(Ordering::Relaxed), 0);
        for expected in [2, 2, 1] {
            assert!(matches!(
                received.try_recv().unwrap(),
                Command::CaptureReady { count, .. } if count == expected
            ));
        }
        assert!(matches!(
            received.try_recv().unwrap(),
            Command::Finish { .. }
        ));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn one_event_drain_stops_at_the_ring_capacity_when_each_pop_is_refilled() {
        let (mut event_producer, mut event_consumer) =
            HeapRb::<WorkerEvent>::new(EVENT_RING_CAPACITY).split();
        for attempt_id in 0..EVENT_RING_CAPACITY {
            event_producer
                .try_push(WorkerEvent::Waiting {
                    attempt_id: attempt_id as u64,
                })
                .unwrap();
        }
        let mut refills = 0;

        let events = collect_event_batch(std::iter::from_fn(|| {
            let event = event_consumer.try_pop()?;
            if refills < EVENT_RING_CAPACITY {
                event_producer
                    .try_push(WorkerEvent::Waiting {
                        attempt_id: (EVENT_RING_CAPACITY + refills) as u64,
                    })
                    .unwrap();
                refills += 1;
            }
            Some(event)
        }));

        assert_eq!(events.len(), EVENT_RING_CAPACITY);
        assert_eq!(refills, EVENT_RING_CAPACITY);
        assert_eq!(event_consumer.occupied_len(), EVENT_RING_CAPACITY);
    }

    #[test]
    fn desired_mute_is_published_before_command_delivery() {
        let (capture, _captured) = HeapRb::<f32>::new(1).split();
        let (_event_producer, events) = HeapRb::<WorkerEvent>::new(1).split();
        let (commands, mut received) = unbounded_channel();
        let state = Arc::new(PublishedState::new());
        state.reset_role(3, 7, Some(Role::Joiner));
        let handle = Handle {
            capture,
            commands,
            events,
            diagnostics: HeapRb::<Stamped>::new(1).split().1,
            state,
            one_session_occupancy: Arc::new(Mutex::new(None)),
            outbound_overflows: Arc::new(AtomicU64::new(0)),
            playout_overflows: Arc::new(AtomicU64::new(0)),
            address_source: vec![Ipv4Addr::LOCALHOST].into(),
            default_route: None,
            local_addresses: vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1).into()],
            identity: None,
            public: None,
            stun_servers: Vec::new(),
            capture_finished: false,
            thread: None,
        };

        handle.set_muted(true).unwrap();

        assert!(handle.muted());
        assert!(matches!(
            received.try_recv().unwrap(),
            Command::SetMuted {
                role_id: 7,
                muted: true
            }
        ));
    }

    #[test]
    fn failed_mute_enqueue_rolls_back_the_published_desire() {
        let (capture, _captured) = HeapRb::<f32>::new(1).split();
        let (_event_producer, events) = HeapRb::<WorkerEvent>::new(1).split();
        let (commands, receiver) = unbounded_channel();
        drop(receiver);
        let state = Arc::new(PublishedState::new());
        state.reset_role(3, 7, Some(Role::Joiner));
        let handle = Handle {
            capture,
            commands,
            events,
            diagnostics: HeapRb::<Stamped>::new(1).split().1,
            state,
            one_session_occupancy: Arc::new(Mutex::new(None)),
            outbound_overflows: Arc::new(AtomicU64::new(0)),
            playout_overflows: Arc::new(AtomicU64::new(0)),
            address_source: vec![Ipv4Addr::LOCALHOST].into(),
            default_route: None,
            local_addresses: vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1).into()],
            identity: None,
            public: None,
            stun_servers: Vec::new(),
            capture_finished: false,
            thread: None,
        };

        assert!(!handle.muted());
        assert_eq!(
            handle.set_muted(true),
            Err(error(WorkerErrorCategory::Engine))
        );
        assert!(!handle.muted());
    }

    #[test]
    fn direct_handle_publishes_exact_state_seats_mute_counters_and_events() {
        let (minter_input, _, minter_overflows) = direct_worker_input_with_playout(1);
        let (mut minter, capability) = mint_loopback(minter_input).unwrap();
        let (joiner_input, _) = direct_worker_input();
        let mut joiner = join_loopback(joiner_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });

        assert_eq!((minter.local_seat(), minter.peer_seat()), (0, 1));
        assert_eq!((joiner.local_seat(), joiner.peer_seat()), (1, 0));
        assert!(!minter.muted());
        assert!(!joiner.peer_muted());
        assert_eq!(minter.gaps(), 0);
        assert_eq!(joiner.gaps(), 0);
        assert_eq!(minter.outbound_overflows(), 0);
        assert_eq!(joiner.playout_overflows(), 0);
        assert!(minter.drain_events().contains(&WorkerEvent::SecureReady {
            attempt_id: 0,
            local_seat: 0,
            peer_seat: 1,
            peer_muted: false,
        }));
        assert!(joiner.drain_events().contains(&WorkerEvent::SecureReady {
            attempt_id: 0,
            local_seat: 1,
            peer_seat: 0,
            peer_muted: false,
        }));

        joiner.set_muted(true).unwrap();
        wait_for(|| minter.peer_muted());
        assert!(joiner.muted());
        assert!(minter.drain_events().contains(&WorkerEvent::PeerMuted {
            attempt_id: 0,
            muted: true,
        }));
        joiner.set_muted(false).unwrap();
        joiner.push_samples(&pcm_frame(0)).unwrap();
        wait_for(|| minter.playout_overflows() == 447);
        assert_eq!(minter_overflows.load(Ordering::Relaxed), 447);
        assert_eq!(minter.gaps(), 0);

        joiner
            .push_samples(&vec![0.0; MIN_RING_CAPACITY + 137])
            .unwrap();
        assert_eq!(joiner.outbound_overflows(), 137);
        assert_eq!(joiner.worker_error(), None);
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn unexpected_signalling_failures_publish_redacted_failure_and_shutdown_error() {
        for (failure, category) in [
            (
                SignallingTestFailure::Accept,
                WorkerErrorCategory::Signalling,
            ),
            (SignallingTestFailure::TaskPanic, WorkerErrorCategory::Panic),
            (
                SignallingTestFailure::ThreadPanic,
                WorkerErrorCategory::Panic,
            ),
        ] {
            let (input, _) = direct_worker_input();
            let (mut minter, capability) = mint_loopback(input).unwrap();
            minter.signalling.as_ref().unwrap().inject(failure);

            wait_for(|| minter.connection() == ConnectionState::Failed);
            let worker_error = error(category);
            assert_eq!(minter.worker_error(), Some(worker_error));
            assert!(minter.drain_events().contains(&WorkerEvent::Failed {
                attempt_id: 0,
                error: worker_error,
            }));
            for diagnostic in [format!("{worker_error:?}"), worker_error.to_string()] {
                assert!(!diagnostic.contains(&capability.uri()));
                assert!(diagnostic.len() < 112);
            }
            assert_eq!(minter.shutdown().value.unwrap_err(), worker_error);
        }
    }

    #[test]
    fn direct_shutdown_joins_before_connection_during_reservation_and_after_ready() {
        let (input, _) = direct_worker_input();
        let (before, capability) = mint_loopback(input).unwrap();
        let started = Instant::now();
        before.shutdown().value.unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        let (stale_input, _) = direct_worker_input();
        assert!(matches!(
            join_loopback(stale_input, &capability.uri()),
            Err(JoinError::Unreachable)
        ));

        let (input, _) = direct_worker_input();
        let (during, capability) = mint_loopback(input).unwrap();
        let reserving = spawn_worker(Role::Joiner);
        let offer = reserving.handle.create_offer().unwrap();
        assert!(matches!(
            bootstrap_offer(capability.capability.clone(), offer),
            JoinOutcome::Answer(_)
        ));
        let started = Instant::now();
        during.shutdown().value.unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        reserving.handle.shutdown().unwrap();

        let (input, _) = direct_worker_input();
        let (ready_minter, capability) = mint_loopback(input).unwrap();
        let (input, _) = direct_worker_input();
        let ready_joiner = join_loopback(input, &capability.uri()).unwrap();
        wait_for(|| {
            ready_minter.connection() == ConnectionState::SecureReady
                && ready_joiner.connection() == ConnectionState::SecureReady
        });
        let started = Instant::now();
        ready_joiner.shutdown().value.unwrap();
        ready_minter.shutdown().value.unwrap();
        assert!(started.elapsed() < Duration::from_millis(750));
    }

    #[test]
    fn expired_lease_and_stale_retire_cannot_mutate_a_newer_attempt() {
        let trace = Trace::default();
        let (input, _) = direct_worker_input();
        let worker = start_dormant_traced(input.into_worker(), trace).unwrap();
        let control = worker.control();
        let admission = Admission::new();
        let first_reservation =
            test_reservation(&admission, Instant::now(), Duration::from_millis(200));
        let first_lease = first_reservation.lease();
        let first_joiner = spawn_worker(Role::Joiner);
        let first_offer = first_joiner.handle.create_offer().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let first = runtime
            .block_on(control.accept_direct_offer(first_lease, first_offer))
            .unwrap();
        wait_for(|| worker.attempt_id() != first.identity.attempt_id);
        assert_eq!(worker.connection(), ConnectionState::Waiting);

        let second_reservation =
            test_reservation(&admission, Instant::now(), Duration::from_millis(200));
        let second_lease = second_reservation.lease();
        let second_joiner = spawn_worker(Role::Joiner);
        let second_offer = second_joiner.handle.create_offer().unwrap();
        let second = runtime
            .block_on(control.accept_direct_offer(second_lease, second_offer))
            .unwrap();
        assert_ne!(first.identity.attempt_id, second.identity.attempt_id);
        assert_ne!(first.identity.lease, second.identity.lease);

        runtime.block_on(control.attach_reservation(first.identity, first_reservation));
        runtime.block_on(control.attach_reservation(second.identity, second_reservation));
        runtime.block_on(control.retire(first.identity));
        assert_eq!(worker.attempt_id(), second.identity.attempt_id);
        assert_eq!(worker.connection(), ConnectionState::Waiting);
        assert_eq!(worker.worker_error(), None);

        wait_for(|| worker.attempt_id() != second.identity.attempt_id);
        assert_eq!(worker.connection(), ConnectionState::Waiting);
        first_joiner.handle.shutdown().unwrap();
        second_joiner.handle.shutdown().unwrap();
        worker.shutdown().unwrap();
    }

    #[test]
    fn authenticated_invalid_answers_are_rejected_before_application_and_attempts_recover() {
        for (answer_fixture, expected) in [
            (
                AnswerFixture::Malformed,
                JoinError::Rejected(RejectReason::MalformedSdp),
            ),
            (
                AnswerFixture::Unsupported,
                JoinError::Rejected(RejectReason::UnsupportedSdp),
            ),
            (AnswerFixture::Impostor, JoinError::UnexpectedPeer),
        ] {
            let mut joiner = spawn_worker(Role::Joiner);
            let (capability, invalid_server) = spawn_authenticated_answer_server(answer_fixture);

            assert_eq!(
                bootstrap_and_apply_answer(&joiner.handle, capability).value,
                Err(expected)
            );
            let invalid_minter = invalid_server.join().unwrap();
            assert!(!joiner.trace.entries().contains(&RouteTrace::AnswerApplied));
            assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);
            assert_eq!(joiner.handle.worker_error(), None);
            invalid_minter.handle.shutdown().unwrap();

            joiner.handle.replace_attempt().unwrap();
            let (capability, valid_server) =
                spawn_authenticated_answer_server(AnswerFixture::Valid);
            bootstrap_and_apply_answer(&joiner.handle, capability)
                .value
                .unwrap();
            let valid_minter = valid_server.join().unwrap();
            wait_ready(&joiner.handle, &valid_minter.handle);
            assert_eq!(
                joiner
                    .trace
                    .entries()
                    .iter()
                    .filter(|entry| matches!(entry, RouteTrace::AnswerApplied))
                    .count(),
                1
            );
            shutdown_pair(joiner, valid_minter);
        }
    }

    #[test]
    fn multi_socket_workers_route_with_the_exact_transmit_source_and_receive_destination() {
        let bind_sockets = || {
            (0..2)
                .map(|_| {
                    let socket = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                    socket.set_nonblocking(true).unwrap();
                    socket
                })
                .collect()
        };
        let joiner = spawn_worker_with_sockets(
            Role::Joiner,
            vec![Ipv4Addr::LOCALHOST],
            bind_sockets(),
            false,
        );
        let minter = spawn_worker_with_sockets(
            Role::Minter,
            vec![Ipv4Addr::LOCALHOST],
            bind_sockets(),
            false,
        );
        let address_count = 2;

        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

        assert_eq!(joiner.handle.local_addresses().len(), address_count);
        assert_eq!(minter.handle.local_addresses().len(), address_count);
        for fixture in [&joiner, &minter] {
            let local_addresses = fixture.handle.local_addresses();
            let entries = fixture.trace.entries();
            assert!(entries.iter().any(|entry| matches!(
                entry,
                RouteTrace::Transmit { source, .. } if *source == local_addresses[1]
            )));
            assert!(entries.iter().any(|entry| matches!(
                entry,
                RouteTrace::Receive { destination, .. } if *destination == local_addresses[1]
            )));
        }

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn two_isolated_workers_negotiate_validated_sdp_and_publish_fixed_seats() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);

        assert_eq!(joiner.handle.peer_address(), None);
        assert_eq!(minter.handle.peer_address(), None);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

        assert_eq!(
            (joiner.handle.local_seat(), joiner.handle.peer_seat()),
            (1, 0)
        );
        assert_eq!(
            (minter.handle.local_seat(), minter.handle.peer_seat()),
            (0, 1)
        );
        assert_eq!(
            joiner.handle.peer_address(),
            Some(minter.handle.local_address())
        );
        assert_eq!(
            minter.handle.peer_address(),
            Some(joiner.handle.local_address())
        );
        assert!(joiner.handle.attempt_reached_secure(0));
        assert!(minter.handle.attempt_reached_secure(0));
        assert!(
            joiner
                .handle
                .drain_events()
                .contains(&WorkerEvent::SecureReady {
                    attempt_id: 0,
                    local_seat: 1,
                    peer_seat: 0,
                    peer_muted: false,
                })
        );
        assert!(
            minter
                .handle
                .drain_events()
                .contains(&WorkerEvent::SecureReady {
                    attempt_id: 0,
                    local_seat: 0,
                    peer_seat: 1,
                    peer_muted: false,
                })
        );

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn fair_timer_progress_reaches_readiness_under_sustained_command_and_udp_load() {
        let joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        let stop = Arc::new(AtomicBool::new(false));
        let load_finished = Arc::new(AtomicBool::new(false));
        let command_stop = stop.clone();
        let command_finished = load_finished.clone();
        let joiner_commands = joiner.handle.commands.clone();
        let minter_commands = minter.handle.commands.clone();
        let command_load = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !command_stop.load(Ordering::Acquire) {
                for _ in 0..16 {
                    let _ = joiner_commands.send(Command::Finish { attempt_id: 0 });
                    let _ = minter_commands.send(Command::Finish { attempt_id: 0 });
                }
                thread::sleep(Duration::from_micros(100));
            }
            command_finished.store(true, Ordering::Release);
        });
        let udp_stop = stop.clone();
        let joiner_address = joiner.handle.local_address();
        let minter_address = minter.handle.local_address();
        let udp_load = thread::spawn(move || {
            let socket = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            while !udp_stop.load(Ordering::Acquire) {
                let _ = socket.send_to(b"load", joiner_address);
                let _ = socket.send_to(b"load", minter_address);
                thread::sleep(Duration::from_micros(100));
            }
        });

        negotiate(&joiner.handle, &minter.handle);
        let deadline = Instant::now() + DEADLINE;
        let ready_under_load = loop {
            if joiner.handle.connection() == ConnectionState::SecureReady
                && minter.handle.connection() == ConnectionState::SecureReady
            {
                break true;
            }
            if load_finished.load(Ordering::Acquire) || Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(1));
        };
        stop.store(true, Ordering::Release);
        command_load.join().unwrap();
        udp_load.join().unwrap();

        assert!(ready_under_load, "readiness stalled behind sustained load");
        assert!(joiner.trace.entries().contains(&RouteTrace::Timeout));
        assert!(minter.trace.entries().contains(&RouteTrace::Timeout));
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn capture_admission_drops_pre_ready_audio_without_overflow_or_replay() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        let pre_ready = vec![0.25; MIN_RING_CAPACITY + 137];

        joiner.handle.push_samples(&pre_ready).unwrap();
        assert_eq!(joiner.handle.outbound_overflows(), 0);
        assert_eq!(
            joiner
                .handle
                .push_samples_lossless(&pre_ready[..137])
                .unwrap(),
            137
        );

        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let frame = pcm_frame(0);
        let expected = expected_ahead(&frame);
        for chunk in [&frame[..1], &frame[1..137], &frame[137..]] {
            joiner.handle.push_samples(chunk).unwrap();
        }
        joiner.handle.finish().unwrap();
        let playout = minter.playout.as_mut().unwrap();
        wait_for(|| playout.occupied_len() == expected.len());
        let actual = std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>();

        assert_eq!(actual, expected);
        assert_eq!(minter.handle.gaps(), 0);
        assert_eq!(joiner.handle.outbound_overflows(), 0);
        assert_eq!(minter.handle.playout_overflows(), 0);
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn capture_admission_uses_one_published_attempt_generation() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let admitted_attempt = joiner.handle.attempt_id();
        joiner
            .handle
            .state
            .attempt_id
            .store(admitted_attempt + 1, Ordering::Release);
        let frame = pcm_frame(0);
        let expected = expected_ahead(&frame);

        joiner.handle.push_samples(&frame).unwrap();
        let playout = minter.playout.as_mut().unwrap();
        wait_for(|| playout.occupied_len() == expected.len());

        assert_eq!(
            std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>(),
            expected
        );
        joiner
            .handle
            .state
            .attempt_id
            .store(admitted_attempt, Ordering::Release);
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn engine_timer_wakeups_drive_ice_dtls_and_trace_exact_udp_routes() {
        let joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

        for (fixture, peer) in [(&joiner, &minter), (&minter, &joiner)] {
            let entries = fixture.trace.entries();
            assert!(entries.contains(&RouteTrace::Timeout));
            assert!(entries.iter().any(|entry| matches!(
                entry,
                RouteTrace::Transmit {
                    protocol: Protocol::Udp,
                    source,
                    destination,
                    ..
                } if *source == fixture.handle.local_address()
                    && *destination == peer.handle.local_address()
            )));
            assert!(entries.iter().any(|entry| matches!(
                entry,
                RouteTrace::Receive {
                    protocol: Protocol::Udp,
                    source,
                    destination,
                } if *source == peer.handle.local_address()
                    && *destination == fixture.handle.local_address()
            )));
        }

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn fifo_mute_commands_publish_ordered_peer_transitions() {
        let joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        minter.handle.drain_events();

        joiner.handle.set_muted(true).unwrap();
        joiner.handle.set_muted(false).unwrap();
        joiner.handle.set_muted(true).unwrap();
        let mut transitions = Vec::new();
        wait_for(|| {
            transitions.extend(
                minter
                    .handle
                    .drain_events()
                    .into_iter()
                    .filter_map(|event| {
                        if let WorkerEvent::PeerMuted { muted, .. } = event {
                            Some(muted)
                        } else {
                            None
                        }
                    }),
            );
            transitions.len() == 3
        });

        assert_eq!(transitions, [true, false, true]);
        assert!(joiner.handle.muted());
        assert!(minter.handle.peer_muted());
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn attempt_generations_tag_events_and_reject_stale_signalling_without_mutation() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        assert_eq!(joiner.handle.attempt_id(), 0);

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();
        assert_eq!(joiner.handle.attempt_id(), 1);
        let (sender, receiver) = sync_channel(1);
        joiner
            .handle
            .send(Command::CreateOffer {
                attempt_id: 0,
                reply: sender,
            })
            .unwrap();
        let stale_reply = receive_reply(receiver).unwrap();
        assert_eq!(stale_reply.attempt_id, 0);
        assert_eq!(
            stale_reply.result.unwrap_err().category,
            WorkerErrorCategory::Protocol
        );
        joiner.handle.barrier().unwrap();
        assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);
        assert_eq!(joiner.handle.worker_error(), None);

        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let events = joiner.handle.drain_events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, WorkerEvent::SecureReady { attempt_id: 0, .. }))
        );
        assert!(events.contains(&WorkerEvent::Waiting { attempt_id: 1 }));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, WorkerEvent::SecureReady { attempt_id: 1, .. }))
        );

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn invalid_signalling_fails_only_the_attempt_and_replacement_exchanges_fresh_media() {
        let mut minter = spawn_worker(Role::Minter);
        let signalling_error = minter
            .handle
            .accept_offer("not SDP".to_owned())
            .unwrap_err();
        assert_eq!(signalling_error.category, WorkerErrorCategory::Signalling);
        wait_for(|| minter.handle.connection() == ConnectionState::Failed);
        assert_eq!(minter.handle.worker_error(), Some(signalling_error));

        minter.handle.replace_attempt().unwrap();
        let mut joiner = spawn_worker(Role::Joiner);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let frame = pcm_frame(3);
        let expected = expected_ahead(&frame);
        joiner.handle.push_samples(&frame).unwrap();
        joiner.handle.finish().unwrap();
        let playout = minter.playout.as_mut().unwrap();
        wait_for(|| playout.occupied_len() == expected.len());
        assert_eq!(
            std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>(),
            expected
        );

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn engine_attempt_error_can_be_replaced_without_restarting_the_worker() {
        let mut joiner = spawn_worker(Role::Joiner);
        let offerer = spawn_worker(Role::Joiner);
        let offer = offerer.handle.create_offer().unwrap();

        let engine_error = joiner.handle.accept_offer(offer).unwrap_err();
        assert_eq!(engine_error.category, WorkerErrorCategory::Engine);
        wait_for(|| joiner.handle.connection() == ConnectionState::Failed);
        assert_eq!(joiner.handle.create_offer().unwrap_err(), engine_error);
        joiner.handle.set_muted(true).unwrap();
        assert!(joiner.handle.muted());

        joiner.handle.replace_attempt().unwrap();
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        assert!(minter.handle.peer_muted());

        shutdown_pair(joiner, minter);
        offerer.handle.shutdown().unwrap();
    }

    #[test]
    fn fingerprint_mismatch_fails_and_both_workers_recover_on_the_same_sockets() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        let joiner_address = joiner.handle.local_address();
        let minter_address = minter.handle.local_address();
        let offer = substitute_fingerprint(&joiner.handle.create_offer().unwrap());
        let answer = minter.handle.accept_offer(offer).unwrap();
        joiner.handle.accept_answer(answer).unwrap();

        wait_for(|| minter.handle.connection() == ConnectionState::Failed);
        let engine_error = error(WorkerErrorCategory::Engine);
        assert!(minter.handle.drain_events().contains(&WorkerEvent::Failed {
            attempt_id: 0,
            error: engine_error,
        }));
        assert_eq!(minter.handle.worker_error(), Some(engine_error));

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();
        assert_eq!(joiner.handle.local_address(), joiner_address);
        assert_eq!(minter.handle.local_address(), minter_address);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

        let started = Instant::now();
        shutdown_pair(joiner, minter);
        assert!(started.elapsed() < Duration::from_millis(750));
    }

    #[test]
    fn failed_worker_shutdown_commands_and_joins_within_a_short_deadline() {
        let minter = spawn_worker(Role::Minter);
        let signalling_error = minter
            .handle
            .accept_offer("not SDP".to_owned())
            .unwrap_err();
        wait_for(|| minter.handle.connection() == ConnectionState::Failed);
        let started = Instant::now();

        assert_eq!(minter.handle.shutdown().unwrap_err(), signalling_error);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn validated_sdp_with_multiple_remote_candidates_can_select_a_reachable_route() {
        let joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        let offer = add_second_candidate(&joiner.handle.create_offer().unwrap());

        let answer = minter.handle.accept_offer(offer).unwrap();
        joiner.handle.accept_answer(answer).unwrap();
        wait_ready(&joiner.handle, &minter.handle);

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn active_media_send_failures_are_lost_packets_and_the_call_continues() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

        for (index, errno) in [Errno::HOSTUNREACH, Errno::NOBUFS, Errno::PERM]
            .into_iter()
            .enumerate()
        {
            joiner.trace.fail_next_send(is_media, errno);
            joiner.handle.push_samples(&pcm_frame(index)).unwrap();
            wait_for(|| !joiner.trace.send_errors_pending());
            joiner.handle.barrier().unwrap();
        }
        let playout = minter.playout.as_mut().unwrap();
        assert!(playout.is_empty(), "a failed send still reached the peer");

        for index in 3..8 {
            joiner.handle.push_samples(&pcm_frame(index)).unwrap();
        }
        wait_for(|| !playout.is_empty());

        assert!(!joiner.handle.thread_finished());
        assert_eq!(joiner.handle.connection(), ConnectionState::SecureReady);
        assert_eq!(minter.handle.connection(), ConnectionState::SecureReady);
        assert_eq!(joiner.handle.worker_error(), None);
        assert_eq!(joiner.handle.send_failures(), 3);
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn send_failures_are_logged_once_per_errno_and_path_per_attempt_and_always_counted() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let local = joiner.handle.local_address();
        let remote = minter.handle.local_address();
        let failure = |attempt, errno: Errno| Diagnostic::SendFailure {
            attempt,
            local,
            remote,
            errno: Some(errno.raw_os_error()),
        };

        for (index, errno) in [Errno::HOSTUNREACH, Errno::HOSTUNREACH, Errno::NETUNREACH]
            .into_iter()
            .enumerate()
        {
            joiner.trace.fail_next_send(is_media, errno);
            joiner.handle.push_samples(&pcm_frame(index)).unwrap();
            wait_for(|| !joiner.trace.send_errors_pending());
        }
        joiner.handle.barrier().unwrap();
        assert_eq!(joiner.handle.send_failures(), 3);
        assert_eq!(
            send_failures_in(&joiner.handle.drain_diagnostics()),
            [
                failure(0, Errno::HOSTUNREACH),
                failure(0, Errno::NETUNREACH)
            ]
        );

        joiner.trace.fail_next_send(is_close_notify, Errno::ACCESS);

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();
        assert_eq!(joiner.handle.worker_error(), None);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        joiner.trace.fail_next_send(is_media, Errno::HOSTUNREACH);
        joiner.handle.push_samples(&pcm_frame(3)).unwrap();
        wait_for(|| !joiner.trace.send_errors_pending());
        joiner.handle.barrier().unwrap();

        assert_eq!(joiner.handle.send_failures(), 5);
        assert_eq!(
            send_failures_in(&joiner.handle.drain_diagnostics()),
            [failure(0, Errno::ACCESS), failure(1, Errno::HOSTUNREACH)]
        );
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn foreign_udp_is_silently_dropped_before_and_after_negotiation() {
        let joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        let stranger = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        stranger
            .send_to(b"pre-SDP stranger", joiner.handle.local_address())
            .unwrap();
        joiner.handle.barrier().unwrap();
        assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);

        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        stranger
            .send_to(b"post-SDP stranger", joiner.handle.local_address())
            .unwrap();
        joiner.handle.barrier().unwrap();
        assert_eq!(joiner.handle.connection(), ConnectionState::SecureReady);
        assert_eq!(joiner.handle.worker_error(), None);

        shutdown_pair(joiner, minter);

        let local: SocketAddr = "127.0.0.1:10000".parse().unwrap();
        let remote: SocketAddr = "127.0.0.1:10001".parse().unwrap();
        let wrong_protocol = Transmit {
            proto: Protocol::Tcp,
            source: local,
            destination: remote,
            contents: DatagramSend::from(Vec::new()),
        };
        assert_eq!(
            validate_transmit(&wrong_protocol, &[local], &[remote])
                .unwrap_err()
                .category,
            WorkerErrorCategory::Protocol
        );
        let wrong_source = Transmit {
            proto: Protocol::Udp,
            source: remote,
            destination: remote,
            contents: DatagramSend::from(Vec::new()),
        };
        assert_eq!(
            validate_transmit(&wrong_source, &[local], &[remote])
                .unwrap_err()
                .category,
            WorkerErrorCategory::Routing
        );
        let wrong_destination = Transmit {
            proto: Protocol::Udp,
            source: local,
            destination: local,
            contents: DatagramSend::from(Vec::new()),
        };
        assert_eq!(
            validate_transmit(&wrong_destination, &[local], &[remote])
                .unwrap_err()
                .category,
            WorkerErrorCategory::Routing
        );
    }

    #[test]
    fn replacing_before_negotiation_stays_joinable_without_a_transmit_route() {
        let mut joiner = spawn_worker(Role::Joiner);

        joiner.handle.replace_attempt().unwrap();

        assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);
        joiner.handle.shutdown().unwrap();
    }

    #[test]
    fn replacement_ignores_close_notify_route_loss_and_builds_one_fresh_attempt() {
        let mut joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let trace = joiner.trace.clone();
        trace.fail_next_send(is_close_notify, Errno::NETUNREACH);

        joiner.handle.replace_attempt().unwrap();

        assert!(!trace.send_errors_pending());
        assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);
        assert_eq!(joiner.handle.worker_error(), None);
        assert_eq!(joiner.handle.attempt_id(), 1);
        assert!(trace.entries().iter().any(|entry| matches!(
            entry,
            RouteTrace::Transmit {
                close_notify: true,
                ..
            }
        )));
        assert_eq!(
            trace
                .entries()
                .iter()
                .filter(|entry| matches!(entry, RouteTrace::EngineConstructed))
                .count(),
            1
        );
        joiner.handle.create_offer().unwrap();
        joiner.handle.shutdown().unwrap();
        let _ = minter.handle.shutdown();
    }

    #[test]
    fn fresh_post_replacement_media_matches_the_exact_render_oracle() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        joiner.handle.push_samples(&pcm_frame(0)).unwrap();
        joiner.handle.finish().unwrap();
        let playout = minter.playout.as_mut().unwrap();
        wait_for(|| !playout.is_empty());
        while playout.try_pop().is_some() {}

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let fresh = pcm_frame(4);
        let expected = expected_ahead(&fresh);
        joiner.handle.push_samples(&fresh).unwrap();
        joiner.handle.finish().unwrap();
        wait_for(|| playout.occupied_len() == expected.len());

        assert_eq!(
            std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>(),
            expected
        );
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn capture_push_failure_discards_command_remainder_before_attempt_replacement() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        joiner
            .handle
            .commands
            .send(Command::InvalidateAudioSender)
            .unwrap();
        joiner.handle.barrier().unwrap();
        let stale = vec![0.75; COMMAND_SAMPLE_CHUNK + 137];
        assert_eq!(joiner.handle.capture.push_slice(&stale), stale.len());
        joiner
            .handle
            .commands
            .send(Command::CaptureReady {
                attempt_id: joiner.handle.attempt_id(),
                count: stale.len(),
            })
            .unwrap();
        let engine_error = error(WorkerErrorCategory::Engine);
        wait_for(|| joiner.handle.connection() == ConnectionState::Failed);
        assert_eq!(joiner.handle.worker_error(), Some(engine_error));

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let fresh = pcm_frame(4);
        let expected = expected_ahead(&fresh);
        joiner.handle.push_samples(&fresh).unwrap();
        joiner.handle.finish().unwrap();
        let playout = minter.playout.as_mut().unwrap();
        wait_for(|| playout.occupied_len() == expected.len());

        assert_eq!(
            std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>(),
            expected
        );
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn automatic_minter_relisten_preserves_capture_fifo_pairing() {
        let (minter_input, _) = direct_worker_input();
        let (mut minter, capability) = mint_loopback(minter_input).unwrap();
        let (first_input, _) = direct_worker_input();
        let first = join_loopback(first_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && first.connection() == ConnectionState::SecureReady
        });
        let old_attempt = minter.attempt_id();
        minter.push_samples(&pcm_frame(0)[..137]).unwrap();
        minter.worker.as_ref().unwrap().barrier().unwrap();
        let delayed = vec![0.75; 137];
        assert_eq!(
            minter.worker.as_mut().unwrap().capture.push_slice(&delayed),
            delayed.len()
        );

        first.shutdown().value.unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::Waiting && minter.attempt_id() > old_attempt
        });
        let fresh_attempt = minter.attempt_id();
        let (replacement_input, mut replacement_playout) = direct_worker_input();
        let replacement = join_loopback(replacement_input, &capability.uri()).unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && replacement.connection() == ConnectionState::SecureReady
        });
        let fresh = pcm_frame(2);
        let expected = expected_ahead(&fresh);
        let worker = minter.worker.as_mut().unwrap();
        assert_eq!(worker.capture.push_slice(&fresh), fresh.len());
        worker
            .commands
            .send(Command::CaptureReady {
                attempt_id: old_attempt,
                count: delayed.len(),
            })
            .unwrap();
        worker
            .commands
            .send(Command::CaptureReady {
                attempt_id: fresh_attempt,
                count: fresh.len(),
            })
            .unwrap();
        wait_for(|| {
            replacement_playout.occupied_len() == expected.len()
                || minter.connection() == ConnectionState::Failed
        });

        assert_eq!(minter.connection(), ConnectionState::SecureReady);
        assert_eq!(
            std::iter::from_fn(|| replacement_playout.try_pop()).collect::<Vec<_>>(),
            expected
        );
        replacement.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn joiner_mute_survives_replacement_as_peer_initial_state() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

        joiner.handle.set_muted(true).unwrap();
        wait_for(|| minter.handle.peer_muted());
        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();

        assert!(joiner.handle.muted());
        assert!(!minter.handle.peer_muted());
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        assert!(minter.handle.peer_muted());

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn role_generation_mute_command_survives_joiner_attempt_replacement() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let role_id = joiner.handle.state.role_id();

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();
        joiner
            .handle
            .commands
            .send(Command::SetMuted {
                role_id,
                muted: true,
            })
            .unwrap();
        joiner.handle.barrier().unwrap();
        assert!(joiner.handle.muted());

        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        assert!(minter.handle.peer_muted());
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn replacing_both_attempts_drops_stale_media_peer_and_capture_state() {
        let mut joiner = spawn_worker_with_live_renderer(Role::Joiner, true);
        let mut minter = spawn_worker_with_live_renderer(Role::Minter, true);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let joiner_address = joiner.handle.local_address();
        let minter_address = minter.handle.local_address();

        joiner.handle.push_samples(&pcm_frame(0)).unwrap();
        joiner.handle.push_samples(&pcm_frame(1)[..137]).unwrap();
        joiner.handle.barrier().unwrap();
        minter.handle.set_muted(true).unwrap();
        wait_for(|| joiner.handle.peer_muted());

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();

        assert_eq!(joiner.handle.local_address(), joiner_address);
        assert_eq!(minter.handle.local_address(), minter_address);
        assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);
        assert_eq!(minter.handle.connection(), ConnectionState::Waiting);
        assert!(!joiner.handle.muted());
        assert!(!joiner.handle.peer_muted());
        assert!(minter.handle.muted());
        assert!(!minter.handle.peer_muted());
        assert_eq!(joiner.handle.gaps(), 0);
        let mut stale_output = [1.0; 960];
        minter.renderer.as_mut().unwrap().render(&mut stale_output);
        assert_eq!(stale_output, [0.0; 960]);

        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        assert!(joiner.handle.peer_muted());
        joiner.handle.push_samples(&pcm_frame(2)).unwrap();
        joiner.handle.barrier().unwrap();
        assert_eq!(joiner.handle.connection(), ConnectionState::SecureReady);
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn same_socket_late_attempt_datagrams_are_authenticated_or_dropped() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        minter.handle.push_samples(&pcm_frame(6)).unwrap();
        minter.handle.barrier().unwrap();
        let late_datagram = minter
            .trace
            .entries()
            .into_iter()
            .find_map(|entry| match entry {
                RouteTrace::Transmit { contents, .. }
                    if contents.len() >= 12
                        && contents[0] >> 6 == 2
                        && contents[1] & 0x7f == 111 =>
                {
                    Some(contents)
                }
                _ => None,
            })
            .expect("old attempt must transmit encrypted RTP");

        replace_attempts(&mut joiner.handle, &mut minter.handle).unwrap();
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        minter.handle.send_raw(late_datagram.to_vec()).unwrap();
        joiner.handle.barrier().unwrap();

        assert_eq!(joiner.handle.connection(), ConnectionState::SecureReady);
        assert_eq!(joiner.handle.worker_error(), None);
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn stale_old_remote_datagrams_are_dropped_after_replacement() {
        let mut joiner = spawn_worker(Role::Joiner);
        let old_minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &old_minter.handle);
        wait_ready(&joiner.handle, &old_minter.handle);
        let old_remote = old_minter.handle.local_address();

        joiner.handle.replace_attempt().unwrap();
        let _ = old_minter.handle.shutdown();
        let stale_sender = StdUdpSocket::bind(old_remote).unwrap();
        let new_minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &new_minter.handle);
        wait_ready(&joiner.handle, &new_minter.handle);
        stale_sender
            .send_to(b"stale old attempt", joiner.handle.local_address())
            .unwrap();
        joiner.handle.barrier().unwrap();

        assert_eq!(joiner.handle.connection(), ConnectionState::SecureReady);
        assert_eq!(joiner.handle.worker_error(), None);
        shutdown_pair(joiner, new_minter);
    }

    #[test]
    fn muted_capture_is_discarded_and_sender_resets_at_both_boundaries() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let stale = pcm_frame(0);
        let muted = pcm_frame(1);
        let fresh = pcm_frame(2);
        let expected = expected_ahead(&fresh);

        joiner.handle.push_samples(&stale[..137]).unwrap();
        joiner.handle.set_muted(true).unwrap();
        joiner.handle.push_samples(&muted).unwrap();
        joiner.handle.set_muted(false).unwrap();
        joiner.handle.push_samples(&fresh).unwrap();
        joiner.handle.finish().unwrap();

        let playout = minter.playout.as_mut().unwrap();
        wait_for(|| playout.occupied_len() == expected.len());
        assert_eq!(
            std::iter::from_fn(|| playout.try_pop()).collect::<Vec<_>>(),
            expected
        );
        shutdown_pair(joiner, minter);
    }

    #[test]
    fn shutdown_drains_close_notify_and_joins_within_a_short_deadline() {
        let joiner = spawn_worker(Role::Joiner);
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
        let trace = joiner.trace.clone();
        trace.fail_next_send(is_close_notify, Errno::NETUNREACH);
        let started = Instant::now();

        joiner.handle.shutdown().unwrap();

        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(!trace.send_errors_pending());
        assert!(trace.entries().iter().any(|entry| matches!(
            entry,
            RouteTrace::Transmit {
                close_notify: true,
                ..
            }
        )));
        minter.handle.shutdown().unwrap();
        assert!(started.elapsed() < Duration::from_millis(750));
    }

    fn shutdown_diagnosed(mut handle: Handle) -> Diagnosed<Result<(), WorkerError>> {
        let value = handle.shutdown_inner();
        Diagnosed {
            value,
            diagnostics: handle.drain_diagnostics(),
        }
    }

    fn first_position(diagnostics: &[Diagnostic], matches: impl Fn(&Diagnostic) -> bool) -> usize {
        diagnostics
            .iter()
            .position(matches)
            .unwrap_or_else(|| panic!("missing diagnostic in {diagnostics:?}"))
    }

    fn send_failures_in(diagnostics: &[Stamped]) -> Vec<Diagnostic> {
        unstamped(diagnostics)
            .into_iter()
            .filter(|diagnostic| matches!(diagnostic, Diagnostic::SendFailure { .. }))
            .collect()
    }

    fn receive_errors_in(diagnostics: &[Stamped]) -> Vec<Diagnostic> {
        unstamped(diagnostics)
            .into_iter()
            .filter(|diagnostic| matches!(diagnostic, Diagnostic::ReceiveError { .. }))
            .collect()
    }

    #[test]
    fn negotiation_diagnostics_trace_candidates_ice_dtls_and_readiness_in_order() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

        let joiner_address = joiner.handle.local_address();
        let minter_address = minter.handle.local_address();
        for (fixture, local_seat, peer) in [
            (&mut joiner, 1, minter_address),
            (&mut minter, 0, joiner_address),
        ] {
            let local = fixture.handle.local_address();
            let diagnostics = unstamped(&fixture.handle.drain_diagnostics());
            let candidates = first_position(&diagnostics, |diagnostic| {
                *diagnostic
                    == Diagnostic::LocalCandidates {
                        attempt: 0,
                        addresses: vec![local],
                    }
            });
            let remote = first_position(&diagnostics, |diagnostic| {
                *diagnostic
                    == Diagnostic::RemoteCandidates {
                        attempt: 0,
                        addresses: vec![peer],
                    }
            });
            let checking = first_position(&diagnostics, |diagnostic| {
                *diagnostic
                    == Diagnostic::IceState {
                        attempt: 0,
                        state: IceState::Checking,
                    }
            });
            let connected = first_position(&diagnostics, |diagnostic| {
                matches!(
                    diagnostic,
                    Diagnostic::IceState {
                        attempt: 0,
                        state: IceState::Connected | IceState::Completed,
                    }
                )
            });
            let dtls = first_position(&diagnostics, |diagnostic| {
                *diagnostic == Diagnostic::DtlsConnected { attempt: 0 }
            });
            let ready = first_position(&diagnostics, |diagnostic| {
                *diagnostic
                    == Diagnostic::SecureReady {
                        attempt: 0,
                        local_seat,
                        peer_seat: 1 - local_seat,
                        peer,
                    }
            });
            assert!(
                candidates < remote
                    && remote < checking
                    && checking < connected
                    && connected < dtls
                    && dtls < ready,
                "out of order: {diagnostics:?}"
            );
        }

        shutdown_pair(joiner, minter);
    }

    #[test]
    fn serialised_session_log_keeps_candidate_addresses_but_no_ice_or_dtls_secrets() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        let offer = joiner.handle.create_offer().unwrap();
        let answer = minter.handle.accept_offer(offer.clone()).unwrap();
        joiner.handle.accept_answer(answer.clone()).unwrap();
        wait_ready(&joiner.handle, &minter.handle);
        let secrets: Vec<String> = [&offer, &answer]
            .into_iter()
            .flat_map(|sdp| sdp.lines())
            .filter_map(|line| {
                ["a=ice-ufrag:", "a=ice-pwd:", "a=fingerprint:sha-256 "]
                    .iter()
                    .find_map(|prefix| line.strip_prefix(prefix))
            })
            .map(str::to_owned)
            .collect();
        assert!(
            secrets.len() >= 6,
            "offer and answer each carry ufrag, pwd and fingerprint"
        );
        let addresses = [joiner.handle.local_address(), minter.handle.local_address()];

        let mut diagnostics = joiner.handle.drain_diagnostics();
        diagnostics.extend(minter.handle.drain_diagnostics());
        let Fixture { handle: joiner, .. } = joiner;
        let Fixture { handle: minter, .. } = minter;
        diagnostics.extend(shutdown_diagnosed(joiner).diagnostics);
        diagnostics.extend(shutdown_diagnosed(minter).diagnostics);
        let mut log = Vec::new();
        crate::headless::events::EventWriter::new(Instant::now(), &mut log)
            .diagnostics(&diagnostics)
            .unwrap();
        let log = String::from_utf8(log).unwrap();

        for secret in &secrets {
            assert!(!log.contains(secret.as_str()), "log leaked {secret}: {log}");
        }
        for forbidden in ["ice-ufrag", "ice-pwd", "fingerprint", "a="] {
            assert!(!log.contains(forbidden), "log contains {forbidden}: {log}");
        }
        for address in addresses {
            assert!(log.contains(&format!("\"{address}\"")), "{log}");
        }
    }

    #[test]
    fn engine_attempt_failure_records_its_category_without_errno() {
        let mut joiner = spawn_worker(Role::Joiner);
        let engine_error = error(WorkerErrorCategory::Engine);
        joiner.handle.control().fail(engine_error);
        wait_for(|| joiner.handle.connection() == ConnectionState::Failed);

        assert!(unstamped(&joiner.handle.drain_diagnostics()).contains(
            &Diagnostic::AttemptFailed {
                attempt: 0,
                error: engine_error,
            }
        ));
        let _ = joiner.handle.shutdown();
    }

    #[test]
    fn receive_errors_are_logged_once_per_errno_and_socket_per_attempt_and_always_counted() {
        let mut joiner = spawn_worker(Role::Joiner);
        let local = joiner.handle.local_address();
        let unreachable = Errno::HOSTUNREACH.raw_os_error();
        let network = Errno::NETUNREACH.raw_os_error();
        let route_error = |attempt, errno| Diagnostic::ReceiveError {
            attempt: Some(attempt),
            local,
            errno: Some(errno),
            ignored: true,
        };
        joiner.handle.drain_diagnostics();

        joiner.handle.inject_receive_errors(unreachable, 3).unwrap();
        joiner.handle.inject_receive_errors(network, 1).unwrap();
        wait_for(|| joiner.handle.receive_errors() == 4);
        assert_eq!(
            receive_errors_in(&joiner.handle.drain_diagnostics()),
            [route_error(0, unreachable), route_error(0, network)]
        );
        assert_eq!(joiner.handle.connection(), ConnectionState::Waiting);

        joiner.handle.replace_attempt().unwrap();
        joiner.handle.inject_receive_errors(unreachable, 2).unwrap();
        wait_for(|| joiner.handle.receive_errors() == 6);
        assert_eq!(
            receive_errors_in(&joiner.handle.drain_diagnostics()),
            [route_error(1, unreachable)]
        );

        let io = Errno::IO.raw_os_error();
        let fatal = WorkerError {
            errno: Some(io),
            ..error(WorkerErrorCategory::Io)
        };
        joiner.handle.inject_receive_errors(io, 1).unwrap();
        wait_for(|| joiner.handle.thread_finished());
        assert_eq!(joiner.handle.receive_errors(), 7);
        let Fixture { handle, .. } = joiner;
        let Diagnosed { value, diagnostics } = shutdown_diagnosed(handle);
        assert_eq!(value, Err(error(WorkerErrorCategory::Io)));
        let diagnostics = unstamped(&diagnostics);
        assert_eq!(
            diagnostics,
            [
                Diagnostic::ReceiveError {
                    attempt: Some(1),
                    local,
                    errno: Some(io),
                    ignored: false,
                },
                Diagnostic::AttemptFailed {
                    attempt: 1,
                    error: fatal,
                },
                Diagnostic::WorkerExit(WorkerExit::Error(fatal)),
            ]
        );
    }

    #[test]
    fn saturated_diagnostic_queue_reports_one_exact_drop_count_without_blocking() {
        let (input, _) = direct_worker_input();
        let mut worker = start_idle(input).unwrap();
        assert!(worker.drain_diagnostics().is_empty());

        worker
            .worker
            .as_ref()
            .unwrap()
            .flood_diagnostics(DIAGNOSTIC_RING_CAPACITY + 7)
            .unwrap();
        let drained = unstamped(&worker.drain_diagnostics());

        assert_eq!(drained.len(), DIAGNOSTIC_RING_CAPACITY + 1);
        assert_eq!(drained.last(), Some(&Diagnostic::LogDropped(7)));
        assert_eq!(
            drained
                .iter()
                .filter(|diagnostic| matches!(diagnostic, Diagnostic::LogDropped(_)))
                .count(),
            1
        );
        assert!(worker.drain_diagnostics().is_empty());
        worker.shutdown().value.unwrap();
    }

    #[test]
    fn shutdown_returns_final_diagnostics_with_worker_exit_on_success_and_error() {
        let (input, _) = direct_worker_input();
        let clean = start_idle(input).unwrap();
        let Diagnosed { value, diagnostics } = clean.shutdown();
        assert_eq!(value, Ok(()));
        assert_eq!(
            unstamped(&diagnostics),
            [Diagnostic::WorkerExit(WorkerExit::Shutdown)]
        );

        let (input, _) = direct_worker_input();
        let mut failed = start_idle(input).unwrap();
        failed.activate_minter().unwrap();
        failed.drain_diagnostics();
        failed.worker.as_ref().unwrap().trigger_fatal_io().unwrap();
        wait_for(|| failed.worker.as_ref().unwrap().thread_finished());
        let io = error(WorkerErrorCategory::Io);
        let Diagnosed { value, diagnostics } = failed.shutdown();
        assert_eq!(value, Err(io));
        assert_eq!(
            unstamped(&diagnostics),
            [
                Diagnostic::AttemptFailed {
                    attempt: 0,
                    error: io,
                },
                Diagnostic::WorkerExit(WorkerExit::Error(io)),
            ]
        );
    }

    #[test]
    fn drained_diagnostics_merge_caller_and_worker_sources_in_production_order() {
        let (input, _) = direct_worker_input();
        let mut worker = start_idle(input).unwrap();
        let early = Stamped::now(Diagnostic::Addresses(vec![Ipv4Addr::LOCALHOST]));
        worker
            .worker
            .as_ref()
            .unwrap()
            .flood_diagnostics(1)
            .unwrap();
        worker
            .diagnostics
            .push(Stamped::now(Diagnostic::JoinStarted(Vec::new())));
        worker.diagnostics.insert(0, early);

        assert_eq!(
            unstamped(&worker.drain_diagnostics()),
            [
                Diagnostic::Addresses(vec![Ipv4Addr::LOCALHOST]),
                Diagnostic::DtlsConnected { attempt: u64::MAX },
                Diagnostic::JoinStarted(Vec::new()),
            ]
        );
        worker.shutdown().value.unwrap();
    }

    fn is_any(_: &[u8]) -> bool {
        true
    }

    fn waiting_joiner(uri: &str) -> (DirectHandle, ReplyCode, HeapCons<[f32; 5]>) {
        let (input, playout) = direct_worker_input();
        let mut joiner = start_idle(input).unwrap();
        let code = joiner.create_reply(uri).unwrap();
        (joiner, code, playout)
    }

    fn both_ready(left: &DirectHandle, right: &DirectHandle) -> bool {
        left.connection() == ConnectionState::SecureReady
            && right.connection() == ConnectionState::SecureReady
    }

    fn drain_until(handle: &mut DirectHandle, wanted: &Diagnostic) -> Vec<Diagnostic> {
        let mut seen = Vec::new();
        wait_for(|| {
            seen.extend(unstamped(&handle.drain_diagnostics()));
            seen.contains(wanted)
        });
        seen
    }

    #[test]
    fn a_pasted_reply_code_connects_through_the_worker_with_audio() {
        let (minter_input, mut minter_playout) = direct_worker_input();
        let (mut minter, link) = mint_loopback(minter_input).unwrap();
        let (mut joiner, code, _) = waiting_joiner(&link.uri());
        assert_eq!(joiner.connection(), ConnectionState::Waiting);

        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &joiner));

        assert_eq!((minter.local_seat(), joiner.local_seat()), (0, 1));
        let frame = pcm_frame(0);
        let expected = expected_ahead(&frame);
        joiner.push_samples(&frame).unwrap();
        joiner.finish().unwrap();
        wait_for(|| minter_playout.occupied_len() == expected.len());
        assert_eq!(
            std::iter::from_fn(|| minter_playout.try_pop()).collect::<Vec<_>>(),
            expected
        );
        drain_until(&mut joiner, &Diagnostic::ReplyContact { attempt: 0 });
        drain_until(&mut minter, &Diagnostic::ReplyAccepted { attempt: 0 });
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn replies_are_refused_without_disturbing_the_link_or_a_call() {
        let (input, _) = direct_worker_input();
        let (mut minter, link) = mint_loopback(input).unwrap();
        let (joiner, code, _) = waiting_joiner(&link.uri());
        let (input, _) = direct_worker_input();
        let (other_minter, other_link) = mint_loopback(input).unwrap();
        let (other_joiner, other_code, _) = waiting_joiner(&other_link.uri());

        assert_eq!(
            minter.accept_reply(other_code.as_str()),
            Err(ReplyError::Invalid)
        );
        let held = minter
            .signalling
            .as_ref()
            .unwrap()
            .admission
            .reserve(Instant::now(), RESERVATION_TIMEOUT)
            .unwrap();
        assert_eq!(minter.accept_reply(code.as_str()), Err(ReplyError::Busy));
        drop(held);

        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &joiner));
        assert_eq!(minter.accept_reply(code.as_str()), Err(ReplyError::Full));
        assert!(both_ready(&minter, &joiner));
        assert_eq!(
            unstamped(&minter.drain_diagnostics())
                .into_iter()
                .filter(|diagnostic| matches!(diagnostic, Diagnostic::ReplyRefused(_)))
                .collect::<Vec<_>>(),
            [ReplyError::Invalid, ReplyError::Busy, ReplyError::Full].map(Diagnostic::ReplyRefused)
        );

        joiner.shutdown().value.unwrap();
        wait_for(|| minter.connection() == ConnectionState::Waiting);
        minter.stop_signalling().unwrap();
        assert_eq!(
            minter.accept_reply(code.as_str()),
            Err(ReplyError::NotListening)
        );
        for handle in [minter, other_minter, other_joiner] {
            handle.shutdown().value.unwrap();
        }
    }

    #[test]
    fn the_same_code_connects_after_an_attempt_that_never_arrived() {
        let trace = Trace::default();
        let (input, _) = direct_worker_input();
        let (mut minter, link) = mint_traced(input, trace.clone());
        let (joiner, code, _) = waiting_joiner(&link.uri());
        for _ in 0..1000 {
            trace.fail_next_send(is_any, Errno::HOSTUNREACH);
        }

        minter
            .try_accept_reply(code.as_str(), Duration::from_millis(300))
            .unwrap();
        drain_until(&mut minter, &Diagnostic::ReplyFailed { attempt: 0 });
        assert_eq!(minter.connection(), ConnectionState::Waiting);
        assert_eq!(minter.worker_error(), None);
        assert_eq!(joiner.connection(), ConnectionState::Waiting);

        trace.send_errors.lock().unwrap().clear();
        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &joiner));
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn a_direct_join_still_works_while_replies_are_possible_and_after_one_leaves() {
        let (input, _) = direct_worker_input();
        let (mut minter, link) = mint_loopback(input).unwrap();
        let (guest, code, _) = waiting_joiner(&link.uri());
        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &guest));
        guest.shutdown().value.unwrap();
        wait_for(|| minter.connection() == ConnectionState::Waiting);

        let (input, _) = direct_worker_input();
        let direct = join_loopback(input, &link.uri()).unwrap();
        wait_for(|| both_ready(&minter, &direct));
        direct.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn a_waiting_minter_reports_when_its_public_address_changes() {
        let first: SocketAddrV4 = "203.0.113.7:50000".parse().unwrap();
        let second: SocketAddrV4 = "203.0.113.8:50001".parse().unwrap();
        let answers = Arc::new(Mutex::new(first));
        let server = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap().to_string();
        let served = answers.clone();
        thread::spawn(move || {
            let mut buffer = [0; 64];
            while let Ok((len, source)) = server.recv_from(&mut buffer) {
                let response = stun::tests::response(&buffer[..len], *served.lock().unwrap());
                let _ = server.send_to(&response, source);
            }
        });
        let (mut input, _) = direct_worker_input();
        input.stun_servers = vec![address];
        let (mut minter, link) = mint_loopback(input).unwrap();
        assert_eq!(link.capability.media().public(), Some(first));

        thread::sleep(PUBLIC_REFRESH * 4);
        let before = unstamped(&minter.drain_diagnostics());
        assert!(before.contains(&Diagnostic::PublicAddress {
            address: Some(first),
            differs_by_server: false,
        }));
        let changed = Diagnostic::PublicAddressChanged(second);
        assert!(!before.contains(&changed));

        assert!(!minter.network_changed());
        *answers.lock().unwrap() = second;
        drain_until(&mut minter, &changed);
        assert!(minter.network_changed());
        *answers.lock().unwrap() = first;
        wait_for(|| !minter.network_changed());
        thread::sleep(PUBLIC_REFRESH * 4);
        assert!(!unstamped(&minter.drain_diagnostics()).contains(&changed));
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn only_an_absent_direct_route_calls_for_a_reply_code() {
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9);
        let absent = |result, outcome| {
            direct_route_absent(
                &[
                    Diagnostic::JoinEndpoint { endpoint, outcome },
                    Diagnostic::BootstrapResult(result),
                ]
                .map(Stamped::now),
            )
        };
        let failed = EndpointOutcome::Failed(BootstrapError::Authentication);
        let stalled = EndpointOutcome::FailedAfterReady(BootstrapError::Timeout);

        assert!(absent(
            BootstrapResult::Unreachable,
            EndpointOutcome::Refused
        ));
        assert!(absent(BootstrapResult::TimedOut, EndpointOutcome::TimedOut));
        assert!(absent(BootstrapResult::Failed, failed));
        assert!(!absent(BootstrapResult::TimedOut, stalled));
        assert!(!absent(BootstrapResult::Busy, EndpointOutcome::Busy));
        assert!(!absent(BootstrapResult::Full, EndpointOutcome::Full));
        assert!(!direct_route_absent(&[]));
    }

    #[test]
    fn an_unused_reply_code_expires_once_and_leaves_the_worker_responsive() {
        let (input, _) = direct_worker_input();
        let (minter, link) = mint_loopback(input).unwrap();
        let (input, _) = direct_worker_input();
        let mut joiner = start_idle(input).unwrap();
        joiner
            .create_reply_for(&link.uri(), Duration::from_millis(100))
            .unwrap();

        wait_for(|| joiner.connection() == ConnectionState::Failed);
        thread::sleep(Duration::from_millis(100));

        assert_eq!(
            joiner.worker_error(),
            Some(error(WorkerErrorCategory::Timeout))
        );
        let failures = unstamped(&joiner.drain_diagnostics())
            .into_iter()
            .filter(|diagnostic| matches!(diagnostic, Diagnostic::AttemptFailed { .. }))
            .count();
        assert_eq!(failures, 1);
        let started = Instant::now();
        joiner.create_reply(&link.uri()).unwrap();
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_forged_first_contact_leaves_the_guest_waiting_for_the_real_one() {
        let (input, _) = direct_worker_input();
        let (mut minter, link) = mint_loopback(input).unwrap();
        let (mut joiner, code, _) = waiting_joiner(&link.uri());
        let reply = Reply::parse(code.as_str(), &link.capability).unwrap();
        let local = reply.credentials(&link.capability, Role::Joiner);
        let remote = reply.credentials(&link.capability, Role::Minter);
        let forged = reply::contact_request((&local.ufrag, &remote.ufrag), &remote.pass);
        let guest = joiner.worker.as_ref().unwrap().local_address();
        let worker = minter.worker.as_ref().unwrap();
        worker.send(Command::SendRawTo(forged, guest)).unwrap();
        worker.barrier().unwrap();
        joiner.worker.as_ref().unwrap().barrier().unwrap();

        assert_eq!(joiner.connection(), ConnectionState::Waiting);
        assert!(
            !unstamped(&joiner.drain_diagnostics())
                .contains(&Diagnostic::ReplyContact { attempt: 0 })
        );

        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &joiner));
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn a_guest_leaving_before_readiness_frees_the_seat_without_ending_the_link() {
        let (input, _) = direct_worker_input();
        let (mut minter, link) = mint_loopback(input).unwrap();
        let trace = Trace::default();
        let is_dtls_data: PacketMatch = |contents| contents.first() == Some(&23);
        for _ in 0..1000 {
            trace.fail_next_send(is_dtls_data, Errno::HOSTUNREACH);
        }
        let (input, _) = direct_worker_input();
        let mut leaver = DirectHandle {
            pending: None,
            strict_router: false,
            worker: Some(start_inner(input.into_worker(), Some(trace)).unwrap()),
            signalling: None,
            capability: None,
            diagnostics: Vec::new(),
        };
        let code = leaver.create_reply(&link.uri()).unwrap();
        minter.accept_reply(code.as_str()).unwrap();
        drain_until(&mut minter, &Diagnostic::DtlsConnected { attempt: 0 });
        drain_until(&mut leaver, &Diagnostic::DtlsConnected { attempt: 0 });

        let _ = leaver.shutdown();
        drain_until(&mut minter, &Diagnostic::ReplyFailed { attempt: 0 });

        assert_eq!(minter.connection(), ConnectionState::Waiting);
        assert!(
            !minter
                .drain_events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::Closed { .. }))
        );
        let (joiner, code, _) = waiting_joiner(&link.uri());
        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &joiner));
        joiner.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    fn poll_until_activated(handle: &mut DirectHandle) -> Activation {
        let mut activation = None;
        wait_for(|| {
            activation = handle.poll_activation();
            activation.is_some()
        });
        activation.unwrap()
    }

    fn silent_link() -> (StdTcpListener, String) {
        let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
            panic!("IPv4 expected")
        };
        (
            listener,
            Capability::mint_test([endpoint]).unwrap().to_uri(),
        )
    }

    #[test]
    fn starting_a_join_or_mint_returns_at_once_and_a_newer_one_replaces_it() {
        let (_listener, silent) = silent_link();
        let stalled = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut input, _) = direct_worker_input();
        input.stun_servers = vec![stalled.local_addr().unwrap().to_string()];
        let mut handle = start_idle(input).unwrap();

        let started = Instant::now();
        handle.begin_joiner(&silent).unwrap();
        assert!(handle.poll_activation().is_none());
        handle.begin_minter().unwrap();
        assert!(handle.poll_activation().is_none());
        assert!(started.elapsed() < Duration::from_millis(200));

        let (input, _) = direct_worker_input();
        let (minter, link) = mint_loopback(input).unwrap();
        handle.begin_joiner(&link.uri()).unwrap();
        assert!(matches!(
            poll_until_activated(&mut handle),
            Activation::Joined { result: Ok(()), .. }
        ));
        wait_for(|| both_ready(&handle, &minter));
        thread::sleep(Duration::from_millis(50));
        assert!(!handle.is_activating());
        assert!(both_ready(&handle, &minter));
        handle.shutdown().value.unwrap();
        minter.shutdown().value.unwrap();
    }

    #[test]
    fn shutdown_during_a_join_is_prompt_and_stops_dialling() {
        let (listener, silent) = silent_link();
        let (input, _) = direct_worker_input();
        let mut handle = start_idle(input).unwrap();
        handle.begin_joiner(&silent).unwrap();
        let (mut dialled, _) = listener.accept().unwrap();

        let started = Instant::now();
        handle.shutdown().value.unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));

        dialled
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut rest = Vec::new();
        assert!(
            std::io::Read::read_to_end(&mut dialled, &mut rest).is_ok(),
            "the abandoned dial is still open"
        );
    }

    #[test]
    fn a_failed_dial_reports_whether_the_direct_route_exists() {
        let (input, _) = direct_worker_input();
        let mut handle = start_idle(input).unwrap();
        let refused = Capability::mint_test([SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9)]).unwrap();
        handle.begin_joiner(&refused.to_uri()).unwrap();
        assert!(matches!(
            poll_until_activated(&mut handle),
            Activation::Joined {
                result: Err(JoinError::Unreachable),
                route_absent: true,
            }
        ));
        assert_eq!(handle.connection(), ConnectionState::Idle);
        handle.shutdown().value.unwrap();
    }

    #[test]
    fn a_new_code_replaces_an_interrupted_guest() {
        let (input, _) = direct_worker_input();
        let (mut minter, link) = mint_loopback(input).unwrap();
        let (lost, code, _) = waiting_joiner(&link.uri());
        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &lost));
        let (returned, new_code, _) = waiting_joiner(&link.uri());
        assert_eq!(
            minter.accept_reply(new_code.as_str()),
            Err(ReplyError::Full)
        );

        let worker = minter.worker.as_ref().unwrap();
        worker.send(Command::PretendInterrupted).unwrap();
        worker.barrier().unwrap();
        assert!(minter.interrupted());
        assert_eq!(
            minter.accept_reply("resonance://reply/nonsense"),
            Err(ReplyError::Invalid)
        );
        assert!(minter.interrupted(), "a bad code must not end the call");
        minter.accept_reply(new_code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &returned));
        assert!(!minter.interrupted());
        wait_for(|| lost.connection() == ConnectionState::Closed);
        for handle in [lost, returned, minter] {
            let _ = handle.shutdown();
        }
    }

    #[test]
    fn a_changed_public_address_or_a_lost_interface_means_the_network_changed() {
        let first: SocketAddrV4 = "203.0.113.7:50000".parse().unwrap();
        let (mut input, _) = direct_worker_input();
        input.stun_servers = vec![stun::tests::server(first)];
        let mut handle = start_idle(input).unwrap();
        handle.activate_minter().unwrap();
        assert!(!handle.network_changed());

        let worker = handle.worker.as_mut().unwrap();
        worker.state.public_changed.store(true, Ordering::Release);
        assert!(handle.network_changed());
        handle.activate_minter().unwrap();
        assert!(!handle.network_changed(), "a new link starts afresh");

        let worker = handle.worker.as_mut().unwrap();
        worker.address_source = vec![Ipv4Addr::LOCALHOST, Ipv4Addr::new(192, 0, 2, 1)].into();
        assert!(
            !handle.network_changed(),
            "an extra address changes nothing"
        );
        let worker = handle.worker.as_mut().unwrap();
        worker.address_source = vec![Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::LOCALHOST].into();
        assert!(handle.network_changed(), "the default route moved");
        let worker = handle.worker.as_mut().unwrap();
        worker.address_source = Vec::new().into();
        assert!(!handle.network_changed(), "offline is not a new network");
        handle.shutdown().value.unwrap();
    }

    #[test]
    fn a_retired_expired_code_shuts_down_cleanly() {
        let (_listener, link) = silent_link();
        let (input, _) = direct_worker_input();
        let mut joiner = start_idle(input).unwrap();
        joiner
            .create_reply_for(&link, Duration::from_millis(50))
            .unwrap();
        wait_for(|| joiner.connection() == ConnectionState::Failed);
        assert!(!joiner.contacted());

        joiner.retire_role().unwrap();

        joiner.shutdown().value.unwrap();
    }

    #[test]
    fn switching_roles_refuses_a_healthy_call_but_leaves_an_interrupted_one() {
        let (input, _) = direct_worker_input();
        let (mut minter, link) = mint_loopback(input).unwrap();
        let (guest, code, _) = waiting_joiner(&link.uri());
        minter.accept_reply(code.as_str()).unwrap();
        wait_for(|| both_ready(&minter, &guest));

        assert_eq!(minter.begin_minter(), Err(DirectError::SecurelyConnected));
        assert!(both_ready(&minter, &guest));

        let worker = minter.worker.as_ref().unwrap();
        worker.send(Command::PretendInterrupted).unwrap();
        worker.barrier().unwrap();
        assert_eq!(minter.begin_minter(), Ok(()));
        wait_for(|| guest.connection() == ConnectionState::Closed);
        for handle in [guest, minter] {
            handle.shutdown().value.unwrap();
        }
    }

    #[test]
    fn a_network_change_during_the_address_lookup_is_noticed() {
        let slow = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut input, _) = direct_worker_input();
        input.stun_servers = vec![slow.local_addr().unwrap().to_string()];
        let mut handle = start_idle(input).unwrap();

        handle.begin_minter().unwrap();
        let elsewhere = Ipv4Addr::new(192, 0, 2, 1);
        handle.worker.as_mut().unwrap().address_source = vec![elsewhere].into();
        wait_for(|| matches!(handle.poll_activation(), Some(Activation::Minted(Ok(_)))));

        assert!(handle.network_changed());
        handle.shutdown().value.unwrap();
    }
}
