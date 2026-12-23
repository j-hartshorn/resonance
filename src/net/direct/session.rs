use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::capability::Capability;
use super::diagnostic::{Diagnosed, Stamped};
use super::runtime::{
    Activation, ConnectionState, DirectError, DirectHandle, JoinError as RuntimeJoinError,
    ReplyError, SessionInput, WorkerError, WorkerEvent, start_idle,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MintError {
    SecurelyConnected,
    Activation(DirectError),
}

impl fmt::Display for MintError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::SecurelyConnected => "minting is unavailable while securely connected",
            Self::Activation(_) => "direct-link mint activation failed",
        })
    }
}

impl std::error::Error for MintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SecurelyConnected => None,
            Self::Activation(error) => Some(error),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionJoinError {
    InvalidCapability,
    SecurelyConnected,
    Activation(RuntimeJoinError),
}

impl fmt::Display for SessionJoinError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidCapability => "invalid direct-link capability",
            Self::SecurelyConnected => "joining is unavailable while securely connected",
            Self::Activation(_) => "direct-link join activation failed",
        })
    }
}

impl std::error::Error for SessionJoinError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Activation(error) => Some(error),
            Self::InvalidCapability | Self::SecurelyConnected => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectSeat {
    Zero,
    One,
}

impl DirectSeat {
    pub(crate) fn as_u8(self) -> u8 {
        match self {
            Self::Zero => 0,
            Self::One => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectStatus {
    Idle {
        desired_muted: bool,
    },
    PreparingLink {
        desired_muted: bool,
    },
    Listening {
        desired_muted: bool,
    },
    LinkStale {
        desired_muted: bool,
    },
    Connecting {
        desired_muted: bool,
    },
    AwaitingPaste {
        desired_muted: bool,
    },
    SecurelyConnected {
        desired_muted: bool,
        peer_muted: bool,
        interrupted: bool,
        local_seat: DirectSeat,
        peer_seat: DirectSeat,
        peer_address: SocketAddr,
    },
    Relistening {
        desired_muted: bool,
    },
    Redialling {
        desired_muted: bool,
    },
    Unreachable {
        desired_muted: bool,
    },
    Rejected {
        desired_muted: bool,
    },
    TimedOut {
        desired_muted: bool,
    },
    RoomFull {
        desired_muted: bool,
    },
    CallEnded {
        desired_muted: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    LinkFailed,
    GuestNotReached,
    NobodyConnected,
    LinkStale,
    NoPublicAddress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyReason {
    NoDirectRoute,
    ConnectionFailed,
    NetworkChanged,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PendingReply {
    pub(crate) code: String,
    pub(crate) expires: Instant,
    pub(crate) strict_router: bool,
    pub(crate) reason: ReplyReason,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DirectCounters {
    pub(crate) underruns: u64,
    pub(crate) outbound_overflows: u64,
    pub(crate) playout_overflows: u64,
    pub(crate) receive_errors: u64,
    pub(crate) send_failures: u64,
    pub(crate) concealed: u64,
    pub(crate) playout_delay_ms: u64,
}

impl DirectStatus {
    pub(crate) fn mint_enabled(self) -> bool {
        self.can_change_role()
    }

    pub(crate) fn join_enabled(self) -> bool {
        self.can_change_role()
    }

    pub(crate) fn reply_enabled(self) -> bool {
        match self {
            Self::Listening { .. } | Self::Relistening { .. } | Self::LinkStale { .. } => true,
            Self::SecurelyConnected {
                interrupted,
                local_seat,
                ..
            } => interrupted && local_seat == DirectSeat::Zero,
            _ => false,
        }
    }

    fn can_change_role(self) -> bool {
        !matches!(
            self,
            Self::SecurelyConnected {
                interrupted: false,
                ..
            }
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerStatus {
    Disconnected {
        desired_muted: bool,
    },
    SecurelyConnected {
        desired_muted: bool,
        peer_muted: bool,
        interrupted: bool,
        local_seat: DirectSeat,
        peer_seat: DirectSeat,
        peer_address: SocketAddr,
    },
}

#[derive(Clone, PartialEq, Eq)]
enum Activated {
    Minted(Result<String, DirectError>),
    Joined {
        result: Result<(), RuntimeJoinError>,
        route_absent: bool,
    },
    Replied(Result<(String, Instant), RuntimeJoinError>),
}

trait WorkerPort {
    fn begin_minter(&mut self) -> Result<(), DirectError>;
    fn begin_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError>;
    fn begin_reply(&mut self, uri: &str) -> Result<(), RuntimeJoinError>;
    fn poll_activation(&mut self) -> Option<Activated>;
    fn accept_reply(&mut self, code: &str) -> Result<u64, ReplyError>;
    fn retire_role(&mut self);
    fn contacted(&self) -> bool;
    fn strict_router(&self) -> bool;
    fn network_changed(&self) -> bool;
    fn lacks_public_address(&self) -> bool;
    fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError>;
    fn status(&self) -> WorkerStatus;
    fn connection(&self) -> ConnectionState;
    fn attempt_id(&self) -> u64;
    fn attempt_reached_secure(&self, attempt_id: u64) -> bool;
    fn worker_error(&self) -> Option<WorkerError>;
    fn outbound_overflows(&self) -> u64;
    fn playout_overflows(&self) -> u64;
    fn receive_errors(&self) -> u64;
    fn send_failures(&self) -> u64;
    fn concealed(&self) -> u64;
    fn playout_delay_ms(&self) -> u64;
    fn drain_events(&mut self) -> Vec<WorkerEvent>;
    fn drain_diagnostics(&mut self) -> Vec<Stamped>;
    fn shutdown(self: Box<Self>) -> Diagnosed<Result<(), WorkerError>>;
}

struct RuntimeWorker(DirectHandle);

impl WorkerPort for RuntimeWorker {
    fn begin_minter(&mut self) -> Result<(), DirectError> {
        self.0.begin_minter()
    }

    fn begin_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError> {
        self.0.begin_joiner(uri)
    }

    fn begin_reply(&mut self, uri: &str) -> Result<(), RuntimeJoinError> {
        self.0.begin_reply(uri)
    }

    fn poll_activation(&mut self) -> Option<Activated> {
        Some(match self.0.poll_activation()? {
            Activation::Minted(result) => Activated::Minted(result.map(|minted| minted.uri())),
            Activation::Joined {
                result,
                route_absent,
            } => Activated::Joined {
                result,
                route_absent,
            },
            Activation::Replied(result) => {
                Activated::Replied(result.map(|code| (code.as_str().to_owned(), code.expires())))
            }
        })
    }

    fn accept_reply(&mut self, code: &str) -> Result<u64, ReplyError> {
        self.0.accept_reply(code)
    }

    fn retire_role(&mut self) {
        let _ = self.0.retire_role();
    }

    fn contacted(&self) -> bool {
        self.0.contacted()
    }

    fn strict_router(&self) -> bool {
        self.0.strict_router()
    }

    fn network_changed(&self) -> bool {
        self.0.network_changed()
    }

    fn lacks_public_address(&self) -> bool {
        self.0.lacks_public_address()
    }

    fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
        self.0.push_samples(samples)
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError> {
        self.0.set_muted(muted)
    }

    fn status(&self) -> WorkerStatus {
        let desired_muted = self.0.muted();
        if self.0.connection() != ConnectionState::SecureReady {
            return WorkerStatus::Disconnected { desired_muted };
        }
        match (
            direct_seat(self.0.local_seat()),
            direct_seat(self.0.peer_seat()),
        ) {
            (Some(local_seat), Some(peer_seat)) => {
                let Some(peer_address) = self.0.peer_address() else {
                    return WorkerStatus::Disconnected { desired_muted };
                };
                WorkerStatus::SecurelyConnected {
                    desired_muted,
                    peer_muted: self.0.peer_muted(),
                    interrupted: self.0.interrupted(),
                    local_seat,
                    peer_seat,
                    peer_address,
                }
            }
            _ => WorkerStatus::Disconnected { desired_muted },
        }
    }

    fn connection(&self) -> ConnectionState {
        self.0.connection()
    }

    fn attempt_id(&self) -> u64 {
        self.0.attempt_id()
    }

    fn attempt_reached_secure(&self, attempt_id: u64) -> bool {
        self.0.attempt_reached_secure(attempt_id)
    }

    fn worker_error(&self) -> Option<WorkerError> {
        self.0.worker_error()
    }

    fn outbound_overflows(&self) -> u64 {
        self.0.outbound_overflows()
    }

    fn playout_overflows(&self) -> u64 {
        self.0.playout_overflows()
    }

    fn receive_errors(&self) -> u64 {
        self.0.receive_errors()
    }

    fn send_failures(&self) -> u64 {
        self.0.send_failures()
    }

    fn concealed(&self) -> u64 {
        self.0.concealed()
    }

    fn playout_delay_ms(&self) -> u64 {
        self.0.playout_delay_ms()
    }

    fn drain_events(&mut self) -> Vec<WorkerEvent> {
        self.0.drain_events()
    }

    fn drain_diagnostics(&mut self) -> Vec<Stamped> {
        self.0.drain_diagnostics()
    }

    fn shutdown(self: Box<Self>) -> Diagnosed<Result<(), WorkerError>> {
        self.0.shutdown()
    }
}

fn direct_seat(seat: u8) -> Option<DirectSeat> {
    match seat {
        0 => Some(DirectSeat::Zero),
        1 => Some(DirectSeat::One),
        _ => None,
    }
}

const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
const NETWORK_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const NETWORK_SETTLES_AFTER: Duration = Duration::from_secs(6);

trait RecoveryContext {
    fn now(&self) -> Instant;
    fn jitter_sample(&mut self) -> u32;
}

struct SystemRecoveryContext;

impl RecoveryContext for SystemRecoveryContext {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn jitter_sample(&mut self) -> u32 {
        let mut bytes = [0; size_of::<u32>()];
        getrandom::fill(&mut bytes)
            .map(|()| u32::from_ne_bytes(bytes))
            .unwrap_or(u32::MAX / 2)
    }
}

#[derive(Clone, Copy)]
struct RetryBackoff {
    next: Duration,
}

impl RetryBackoff {
    fn new() -> Self {
        Self {
            next: INITIAL_RETRY_DELAY,
        }
    }

    fn reset(&mut self) {
        self.next = INITIAL_RETRY_DELAY;
    }

    fn schedule(&mut self, now: Instant, jitter_sample: u32) -> Instant {
        let base = self.next;
        self.next = self.next.saturating_mul(2).min(MAX_RETRY_DELAY);
        now + jittered(base, jitter_sample)
    }
}

fn jittered(base: Duration, sample: u32) -> Duration {
    let base_nanos = base.as_nanos();
    let spread = base_nanos / 5;
    let offset = spread * 2 * u128::from(sample) / u128::from(u32::MAX);
    Duration::from_nanos((base_nanos - spread + offset) as u64)
}

struct MinterState {
    attempt_id: u64,
    connected: bool,
    pasted_attempt: Option<u64>,
    link_stale: bool,
}

enum JoinerPhase {
    Connecting,
    PreparingReply(ReplyReason),
    AwaitingPaste(PendingReply),
    Ended,
    RetryAt(Instant),
    Unreachable,
    Rejected,
    TimedOut,
    RoomFull,
}

struct JoinerState {
    target: Capability,
    attempt_id: u64,
    connected: bool,
    retrying: bool,
    redialling: bool,
    by_reply: bool,
    phase: JoinerPhase,
    backoff: RetryBackoff,
}

impl JoinerState {
    fn new(target: Capability, attempt_id: u64) -> Self {
        Self {
            target,
            attempt_id,
            connected: false,
            retrying: false,
            redialling: false,
            by_reply: false,
            phase: JoinerPhase::Connecting,
            backoff: RetryBackoff::new(),
        }
    }

    fn apply_activation(
        &mut self,
        activation: Result<(), RuntimeJoinError>,
        recovery: bool,
        context: &mut dyn RecoveryContext,
    ) {
        match activation {
            Ok(()) => self.phase = JoinerPhase::Connecting,
            Err(RuntimeJoinError::SecurelyConnected) => {
                self.connected = true;
                self.retrying = false;
                self.backoff.reset();
                self.phase = JoinerPhase::Connecting;
            }
            Err(RuntimeJoinError::Busy) => self.schedule_retry(context),
            Err(RuntimeJoinError::Full) => self.phase = JoinerPhase::RoomFull,
            Err(RuntimeJoinError::Rejected(_) | RuntimeJoinError::UnexpectedPeer) => {
                self.phase = JoinerPhase::Rejected;
            }
            Err(RuntimeJoinError::Unreachable) => {
                if recovery {
                    self.schedule_retry(context);
                } else {
                    self.phase = JoinerPhase::Unreachable;
                }
            }
            Err(RuntimeJoinError::TimedOut) => {
                if recovery {
                    self.schedule_retry(context);
                } else {
                    self.phase = JoinerPhase::TimedOut;
                }
            }
            Err(RuntimeJoinError::InvalidCapability | RuntimeJoinError::Setup) => {
                if recovery {
                    self.schedule_retry(context);
                } else {
                    self.phase = JoinerPhase::Rejected;
                }
            }
        }
    }

    fn schedule_retry(&mut self, context: &mut dyn RecoveryContext) {
        self.retrying = true;
        let now = context.now();
        let sample = context.jitter_sample();
        self.phase = JoinerPhase::RetryAt(self.backoff.schedule(now, sample));
    }
}

enum ApplicationRole {
    Idle,
    PreparingLink,
    Minter(MinterState),
    Joiner(JoinerState),
}

pub(crate) struct DirectSession {
    worker: Option<Box<dyn WorkerPort>>,
    recovery: Box<dyn RecoveryContext>,
    role: ApplicationRole,
    cached_uri: Option<String>,
    failed_mint: Option<DirectError>,
    notice: Option<Notice>,
    next_network_check: Option<Instant>,
    network_changed_at: Option<Instant>,
    underruns: Arc<AtomicU64>,
    events: Vec<WorkerEvent>,
}

impl DirectSession {
    pub(crate) fn new(input: SessionInput, underruns: Arc<AtomicU64>) -> Result<Self, DirectError> {
        let worker = start_idle(input)?;
        Ok(Self {
            underruns,
            ..Self::with_worker(Box::new(RuntimeWorker(worker)))
        })
    }

    fn with_worker(worker: Box<dyn WorkerPort>) -> Self {
        Self::with_worker_and_recovery(worker, Box::new(SystemRecoveryContext))
    }

    fn with_worker_and_recovery(
        worker: Box<dyn WorkerPort>,
        recovery: Box<dyn RecoveryContext>,
    ) -> Self {
        Self {
            worker: Some(worker),
            recovery,
            role: ApplicationRole::Idle,
            cached_uri: None,
            failed_mint: None,
            notice: None,
            next_network_check: None,
            network_changed_at: None,
            underruns: Arc::new(AtomicU64::new(0)),
            events: Vec::new(),
        }
    }

    pub(crate) fn mint(&mut self) -> Result<Option<String>, MintError> {
        if self.worker_status().is_healthy_call() {
            return Err(MintError::SecurelyConnected);
        }
        let link_is_current = !self.worker_status().is_secure()
            && !self.worker_mut().network_changed()
            && !self.worker_mut().lacks_public_address();
        if link_is_current && let Some(uri) = &self.cached_uri {
            return Ok(Some(uri.clone()));
        }
        self.network_changed_at = None;
        let old_role = std::mem::replace(&mut self.role, ApplicationRole::PreparingLink);
        let old_cached_uri = self.cached_uri.take();
        match self.worker_mut().begin_minter() {
            Ok(()) => self.advance_activation(),
            Err(DirectError::SecurelyConnected) => {
                self.role = old_role;
                self.cached_uri = old_cached_uri;
                return Err(MintError::SecurelyConnected);
            }
            Err(error) => {
                self.role = ApplicationRole::Idle;
                return Err(MintError::Activation(error));
            }
        }
        match self.failed_mint.take() {
            Some(error) => Err(MintError::Activation(error)),
            None => Ok(self.cached_uri.clone()),
        }
    }

    pub(crate) fn link(&self) -> Option<&str> {
        self.cached_uri.as_deref()
    }

    pub(crate) fn accept_reply(&mut self, code: &str) -> Result<(), ReplyError> {
        let attempt_id = self.worker_mut().accept_reply(code)?;
        if let ApplicationRole::Minter(minter) = &mut self.role {
            minter.pasted_attempt = Some(attempt_id);
        }
        Ok(())
    }

    pub(crate) fn pending_reply(&self) -> Option<&PendingReply> {
        let contacted = self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.contacted());
        match &self.role {
            _ if contacted => None,
            ApplicationRole::Joiner(JoinerState {
                phase: JoinerPhase::AwaitingPaste(reply),
                ..
            }) => Some(reply),
            _ => None,
        }
    }

    pub(crate) fn cancel_join(&mut self) {
        if matches!(self.role, ApplicationRole::Joiner(_)) {
            self.worker_mut().retire_role();
            self.role = ApplicationRole::Idle;
        }
    }

    pub(crate) fn take_notice(&mut self) -> Option<Notice> {
        self.failed_mint
            .take()
            .map(|_| Notice::LinkFailed)
            .or(self.notice.take())
    }

    fn worker_mut(&mut self) -> &mut dyn WorkerPort {
        self.worker
            .as_deref_mut()
            .expect("session worker remains owned")
    }

    fn advance_activation(&mut self) {
        while let Some(activated) = self.worker_mut().poll_activation() {
            let attempt_id = self.worker_mut().attempt_id();
            match activated {
                Activated::Minted(Ok(uri)) => {
                    self.cached_uri = Some(uri);
                    self.role = ApplicationRole::Minter(MinterState {
                        attempt_id,
                        connected: false,
                        pasted_attempt: None,
                        link_stale: false,
                    });
                    if self.worker_mut().lacks_public_address() {
                        self.notice = Some(Notice::NoPublicAddress);
                    }
                }
                Activated::Minted(Err(error)) => {
                    self.failed_mint = Some(error);
                    self.role = ApplicationRole::Idle;
                }
                Activated::Joined {
                    result,
                    route_absent,
                } => {
                    let ApplicationRole::Joiner(joiner) = &mut self.role else {
                        continue;
                    };
                    joiner.attempt_id = attempt_id;
                    if route_absent && !joiner.redialling {
                        self.request_reply(ReplyReason::NoDirectRoute);
                    } else {
                        let redialling = joiner.redialling;
                        joiner.apply_activation(result, redialling, self.recovery.as_mut());
                    }
                }
                Activated::Replied(result) => {
                    let strict_router = self.worker_mut().strict_router();
                    if let ApplicationRole::Joiner(joiner) = &mut self.role
                        && let JoinerPhase::PreparingReply(reason) = joiner.phase
                    {
                        joiner.attempt_id = attempt_id;
                        joiner.phase = match result {
                            Ok((code, expires)) => JoinerPhase::AwaitingPaste(PendingReply {
                                code,
                                expires,
                                strict_router,
                                reason,
                            }),
                            Err(_) => JoinerPhase::Unreachable,
                        };
                    }
                }
            }
        }
    }

    fn request_reply(&mut self, reason: ReplyReason) {
        let ApplicationRole::Joiner(joiner) = &self.role else {
            return;
        };
        let target = joiner.target.to_uri();
        let begun = self.worker_mut().begin_reply(&target);
        let ApplicationRole::Joiner(joiner) = &mut self.role else {
            return;
        };
        match begun {
            Err(RuntimeJoinError::SecurelyConnected) => return,
            Ok(()) => joiner.phase = JoinerPhase::PreparingReply(reason),
            Err(_) => joiner.phase = JoinerPhase::Unreachable,
        }
        joiner.by_reply = true;
        joiner.connected = false;
        self.advance_activation();
    }

    pub(crate) fn validate_join(&self, uri: &str) -> Result<(), SessionJoinError> {
        Capability::parse(uri).map_err(|_| SessionJoinError::InvalidCapability)?;
        self.validate_join_status()
    }

    pub(crate) fn join(&mut self, uri: &str) -> Result<(), SessionJoinError> {
        let target = Capability::parse(uri).map_err(|_| SessionJoinError::InvalidCapability)?;
        self.validate_join_status()?;
        self.network_changed_at = None;
        let old_role = std::mem::replace(&mut self.role, ApplicationRole::Idle);
        let old_cached_uri = self.cached_uri.take();
        let begun = self.worker_mut().begin_joiner(uri);
        if begun == Err(RuntimeJoinError::SecurelyConnected) {
            self.role = old_role;
            self.cached_uri = old_cached_uri;
            return Err(SessionJoinError::SecurelyConnected);
        }
        let attempt_id = self.worker_mut().attempt_id();
        let mut joiner = JoinerState::new(target, attempt_id);
        if begun.is_err() {
            joiner.apply_activation(begun, false, self.recovery.as_mut());
        }
        self.role = ApplicationRole::Joiner(joiner);
        self.advance_activation();
        Ok(())
    }

    fn validate_join_status(&self) -> Result<(), SessionJoinError> {
        if self.worker_status().is_healthy_call() {
            Err(SessionJoinError::SecurelyConnected)
        } else {
            Ok(())
        }
    }

    fn worker_status(&self) -> WorkerStatus {
        self.worker
            .as_ref()
            .expect("session worker remains owned")
            .status()
    }

    pub(crate) fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
        self.worker
            .as_mut()
            .expect("session worker remains owned")
            .push_samples(samples)
    }

    pub(crate) fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError> {
        self.worker
            .as_mut()
            .expect("session worker remains owned")
            .set_muted(muted)
    }

    pub(crate) fn status(&mut self) -> DirectStatus {
        let events = self.worker_mut().drain_events();
        self.events.extend(events);
        self.observe_pasted_attempt();
        self.advance_activation();
        self.observe_reply_call();
        let now = self.recovery.now();
        let worker = self.worker.as_mut().expect("session worker remains owned");
        let retry_target =
            update_recovery(&mut self.role, worker.as_ref(), self.recovery.as_mut(), now);
        if let Some(target) = retry_target {
            let begun = worker.begin_joiner(&target);
            let attempt_id = worker.attempt_id();
            let ApplicationRole::Joiner(joiner) = &mut self.role else {
                unreachable!("only a joiner redials")
            };
            joiner.attempt_id = attempt_id;
            joiner.redialling = true;
            joiner.phase = JoinerPhase::Connecting;
            if begun.is_err() {
                joiner.apply_activation(begun, true, self.recovery.as_mut());
            }
            self.advance_activation();
        }
        self.check_network(now);
        self.retire_finished_attempt();
        let contacted = self.worker_mut().contacted();
        project_status(&self.role, self.worker_status(), contacted)
    }

    fn observe_pasted_attempt(&mut self) {
        let worker = self
            .worker
            .as_deref()
            .expect("session worker remains owned");
        let ApplicationRole::Minter(minter) = &mut self.role else {
            return;
        };
        let Some(attempt_id) = minter.pasted_attempt else {
            return;
        };
        let still_trying =
            worker.attempt_id() == attempt_id && worker.connection() == ConnectionState::Waiting;
        if !still_trying {
            minter.pasted_attempt = None;
            if !worker.attempt_reached_secure(attempt_id) {
                self.notice = Some(Notice::GuestNotReached);
            }
        }
    }

    fn observe_reply_call(&mut self) {
        let worker = self
            .worker
            .as_deref()
            .expect("session worker remains owned");
        let ApplicationRole::Joiner(joiner) = &mut self.role else {
            return;
        };
        if !joiner.by_reply {
            return;
        }
        let connection = worker.connection();
        let over = matches!(
            connection,
            ConnectionState::Closed | ConnectionState::Failed
        );
        match joiner.phase {
            JoinerPhase::AwaitingPaste(_) if connection == ConnectionState::SecureReady => {
                joiner.connected = true;
                joiner.phase = JoinerPhase::Connecting;
            }
            JoinerPhase::AwaitingPaste(_) | JoinerPhase::Connecting
                if over && worker.attempt_reached_secure(joiner.attempt_id) =>
            {
                joiner.phase = JoinerPhase::Ended;
            }
            JoinerPhase::AwaitingPaste(_) if over && worker.contacted() => {
                self.request_reply(ReplyReason::ConnectionFailed);
            }
            JoinerPhase::AwaitingPaste(_) if over => {
                joiner.phase = JoinerPhase::TimedOut;
                self.notice = Some(Notice::NobodyConnected);
            }
            _ => {}
        }
    }

    fn retire_finished_attempt(&mut self) {
        let finished = matches!(
            &self.role,
            ApplicationRole::Joiner(JoinerState {
                phase: JoinerPhase::Ended
                    | JoinerPhase::TimedOut
                    | JoinerPhase::Rejected
                    | JoinerPhase::Unreachable,
                ..
            })
        );
        let worker = self.worker_mut();
        if finished
            && matches!(
                worker.connection(),
                ConnectionState::Closed | ConnectionState::Failed
            )
        {
            worker.retire_role();
        }
    }

    fn check_network(&mut self, now: Instant) {
        if self.next_network_check.is_some_and(|next| now < next) {
            return;
        }
        self.next_network_check = Some(now + NETWORK_CHECK_INTERVAL);
        let status = self.worker_status();
        let interrupted = status.is_secure() && !status.is_healthy_call();
        let watching = match &self.role {
            ApplicationRole::Minter(_) => !status.is_secure() || interrupted,
            ApplicationRole::Joiner(joiner) => {
                joiner.by_reply
                    && (interrupted || matches!(joiner.phase, JoinerPhase::AwaitingPaste(_)))
            }
            ApplicationRole::Idle | ApplicationRole::PreparingLink => false,
        };
        if !watching {
            self.network_changed_at = None;
            return;
        }
        let changed = self.worker_mut().network_changed();
        self.network_changed_at = changed.then(|| self.network_changed_at.unwrap_or(now));
        let settled = self
            .network_changed_at
            .is_some_and(|changed_at| now.duration_since(changed_at) >= NETWORK_SETTLES_AFTER);
        if let ApplicationRole::Minter(minter) = &mut self.role {
            if settled && !minter.link_stale {
                self.notice = Some(Notice::LinkStale);
            }
            minter.link_stale = settled;
        } else if settled {
            self.network_changed_at = None;
            self.request_reply(ReplyReason::NetworkChanged);
        }
    }

    pub(crate) fn drain_events(&mut self) -> Vec<WorkerEvent> {
        std::mem::take(&mut self.events)
    }

    pub(crate) fn drain_diagnostics(&mut self) -> Vec<Stamped> {
        self.worker
            .as_mut()
            .expect("session worker remains owned")
            .drain_diagnostics()
    }

    pub(crate) fn counters(&self) -> DirectCounters {
        let worker = self.worker.as_ref().expect("session worker remains owned");
        DirectCounters {
            underruns: self.underruns.load(Ordering::Relaxed),
            outbound_overflows: worker.outbound_overflows(),
            playout_overflows: worker.playout_overflows(),
            receive_errors: worker.receive_errors(),
            send_failures: worker.send_failures(),
            concealed: worker.concealed(),
            playout_delay_ms: worker.playout_delay_ms(),
        }
    }

    pub(crate) fn shutdown(mut self) -> Diagnosed<Result<(), WorkerError>> {
        self.observe_reply_call();
        self.retire_finished_attempt();
        self.worker
            .take()
            .expect("session worker remains owned")
            .shutdown()
    }
}

impl WorkerStatus {
    fn is_secure(self) -> bool {
        matches!(self, Self::SecurelyConnected { .. })
    }

    fn is_healthy_call(self) -> bool {
        matches!(
            self,
            Self::SecurelyConnected {
                interrupted: false,
                ..
            }
        )
    }

    fn desired_muted(self) -> bool {
        match self {
            Self::Disconnected { desired_muted }
            | Self::SecurelyConnected { desired_muted, .. } => desired_muted,
        }
    }
}

fn update_recovery(
    role: &mut ApplicationRole,
    worker: &dyn WorkerPort,
    context: &mut dyn RecoveryContext,
    now: Instant,
) -> Option<String> {
    let connection = worker.connection();
    let attempt_id = worker.attempt_id();
    match role {
        ApplicationRole::Idle | ApplicationRole::PreparingLink => None,
        ApplicationRole::Joiner(joiner) if joiner.by_reply => None,
        ApplicationRole::Minter(minter) => {
            let missed_ready = !minter.connected
                && (matches!(
                    connection,
                    ConnectionState::Closed | ConnectionState::Failed
                ) || attempt_id != minter.attempt_id)
                && worker.attempt_reached_secure(minter.attempt_id);
            if connection == ConnectionState::SecureReady || missed_ready {
                minter.connected = true;
            }
            minter.attempt_id = attempt_id;
            None
        }
        ApplicationRole::Joiner(joiner) => {
            if connection == ConnectionState::SecureReady {
                joiner.connected = true;
                joiner.retrying = false;
                joiner.attempt_id = attempt_id;
                joiner.backoff.reset();
                joiner.phase = JoinerPhase::Connecting;
                return None;
            }
            if matches!(joiner.phase, JoinerPhase::Connecting)
                && connection != ConnectionState::Waiting
            {
                if !joiner.connected
                    && (matches!(
                        connection,
                        ConnectionState::Closed | ConnectionState::Failed
                    ) || attempt_id != joiner.attempt_id)
                    && worker.attempt_reached_secure(joiner.attempt_id)
                {
                    joiner.connected = true;
                    joiner.retrying = false;
                    joiner.backoff.reset();
                }
                if joiner.connected || joiner.retrying {
                    joiner.schedule_retry(context);
                } else {
                    joiner.phase = if worker.worker_error().is_some_and(|error| {
                        error.category == super::runtime::WorkerErrorCategory::Timeout
                    }) {
                        JoinerPhase::TimedOut
                    } else {
                        JoinerPhase::Rejected
                    };
                }
            }
            match joiner.phase {
                JoinerPhase::RetryAt(deadline) if deadline <= now => Some(joiner.target.to_uri()),
                _ => None,
            }
        }
    }
}

fn project_status(role: &ApplicationRole, worker: WorkerStatus, contacted: bool) -> DirectStatus {
    let desired_muted = worker.desired_muted();
    match (role, worker) {
        (
            ApplicationRole::Minter(_) | ApplicationRole::Joiner(_),
            WorkerStatus::SecurelyConnected {
                peer_muted,
                interrupted,
                local_seat,
                peer_seat,
                peer_address,
                ..
            },
        ) => DirectStatus::SecurelyConnected {
            desired_muted,
            peer_muted,
            interrupted,
            local_seat,
            peer_seat,
            peer_address,
        },
        (ApplicationRole::Minter(minter), WorkerStatus::Disconnected { .. }) => {
            if minter.pasted_attempt.is_some() {
                DirectStatus::Connecting { desired_muted }
            } else if minter.link_stale {
                DirectStatus::LinkStale { desired_muted }
            } else if minter.connected {
                DirectStatus::Relistening { desired_muted }
            } else {
                DirectStatus::Listening { desired_muted }
            }
        }
        (ApplicationRole::Joiner(joiner), WorkerStatus::Disconnected { .. }) => {
            match &joiner.phase {
                JoinerPhase::Connecting if joiner.connected || joiner.retrying => {
                    DirectStatus::Redialling { desired_muted }
                }
                JoinerPhase::Connecting | JoinerPhase::PreparingReply(_) => {
                    DirectStatus::Connecting { desired_muted }
                }
                JoinerPhase::AwaitingPaste(_) if contacted => {
                    DirectStatus::Connecting { desired_muted }
                }
                JoinerPhase::AwaitingPaste(_) => DirectStatus::AwaitingPaste { desired_muted },
                JoinerPhase::Ended => DirectStatus::CallEnded { desired_muted },
                JoinerPhase::RetryAt(_) => DirectStatus::Redialling { desired_muted },
                JoinerPhase::Unreachable => DirectStatus::Unreachable { desired_muted },
                JoinerPhase::Rejected => DirectStatus::Rejected { desired_muted },
                JoinerPhase::TimedOut => DirectStatus::TimedOut { desired_muted },
                JoinerPhase::RoomFull => DirectStatus::RoomFull { desired_muted },
            }
        }
        (ApplicationRole::PreparingLink, _) => DirectStatus::PreparingLink { desired_muted },
        (ApplicationRole::Idle, _) => DirectStatus::Idle { desired_muted },
    }
}

impl fmt::Debug for DirectSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DirectSession(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::{Ipv4Addr, TcpStream};
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::audio::brir::Brirs;
    use crate::audio::playback::live_core;
    use crate::net::direct::capability::Capability;
    use crate::net::direct::diagnostic::{Diagnostic, WorkerExit};
    use crate::net::direct::runtime::{JoinError, join_loopback};

    use super::*;

    const FAKE_REPLY: &str = "resonance://reply/private-test-code-";
    const FAKE_URI: &str = "resonance://join/private-test-capability";
    const VALID_URI: &str = "resonance://join/AgJ_AAABG1nAqAEC__8BAcCoAQIXcMsAcQUXcSAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const PEER_ADDRESS: SocketAddr =
        SocketAddr::V4(std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7000));

    struct FakeState {
        activations: usize,
        activation_results: VecDeque<Result<String, DirectError>>,
        join_activations: usize,
        join_results: VecDeque<Result<(), RuntimeJoinError>>,
        join_targets: Vec<String>,
        worker_status: WorkerStatus,
        connection: ConnectionState,
        attempt_id: u64,
        secure_attempt: Option<u64>,
        secure_queries: usize,
        worker_error: Option<WorkerError>,
        drains: usize,
        pushed_samples: Vec<f32>,
        mute_requests: Vec<bool>,
        push_error: Option<WorkerError>,
        mute_error: Option<WorkerError>,
        shutdowns: usize,
        shutdown_result: Result<(), WorkerError>,
        outbound_overflows: u64,
        playout_overflows: u64,
        receive_errors: u64,
        send_failures: u64,
        events: Vec<WorkerEvent>,
        activated: Option<Activated>,
        hold_activation: bool,
        route_absent: bool,
        reply_targets: Vec<String>,
        pasted: Vec<String>,
        paste_result: Result<(), ReplyError>,
        retirements: usize,
        contacted: bool,
        strict_router: bool,
        network_changed: bool,
        lacks_public_address: bool,
        paste_fails_at_once: bool,
    }

    impl Default for FakeState {
        fn default() -> Self {
            Self {
                activations: 0,
                activation_results: VecDeque::new(),
                join_activations: 0,
                join_results: VecDeque::new(),
                join_targets: Vec::new(),
                worker_status: WorkerStatus::Disconnected {
                    desired_muted: false,
                },
                connection: ConnectionState::Idle,
                attempt_id: 0,
                secure_attempt: None,
                secure_queries: 0,
                worker_error: None,
                drains: 0,
                pushed_samples: Vec::new(),
                mute_requests: Vec::new(),
                push_error: None,
                mute_error: None,
                shutdowns: 0,
                shutdown_result: Ok(()),
                outbound_overflows: 0,
                playout_overflows: 0,
                receive_errors: 0,
                send_failures: 0,
                events: Vec::new(),
                activated: None,
                hold_activation: false,
                route_absent: false,
                reply_targets: Vec::new(),
                pasted: Vec::new(),
                paste_result: Ok(()),
                retirements: 0,
                contacted: false,
                strict_router: false,
                network_changed: false,
                lacks_public_address: false,
                paste_fails_at_once: false,
            }
        }
    }

    impl FakeState {
        fn leave_call(&mut self) -> Result<(), DirectError> {
            if self.worker_status.is_healthy_call() {
                return Err(DirectError::SecurelyConnected);
            }
            self.worker_status = WorkerStatus::Disconnected {
                desired_muted: self.worker_status.desired_muted(),
            };
            Ok(())
        }
    }

    #[derive(Clone)]
    struct FakeControl(Arc<Mutex<FakeState>>);

    impl FakeControl {
        fn activations(&self) -> usize {
            self.0.lock().unwrap().activations
        }

        fn join_activations(&self) -> usize {
            self.0.lock().unwrap().join_activations
        }

        fn join_targets(&self) -> Vec<String> {
            self.0.lock().unwrap().join_targets.clone()
        }

        fn drains(&self) -> usize {
            self.0.lock().unwrap().drains
        }

        fn set_status(&self, status: WorkerStatus) {
            let mut state = self.0.lock().unwrap();
            state.connection = if matches!(status, WorkerStatus::SecurelyConnected { .. }) {
                state.secure_attempt = Some(state.attempt_id);
                state.worker_error = None;
                ConnectionState::SecureReady
            } else if state.connection == ConnectionState::SecureReady {
                ConnectionState::Closed
            } else {
                ConnectionState::Idle
            };
            state.worker_status = status;
        }

        fn lose_after_unobserved_secure(&self, advance_attempt: bool) {
            let mut state = self.0.lock().unwrap();
            state.secure_attempt = Some(state.attempt_id);
            if advance_attempt {
                state.attempt_id += 1;
                state.connection = ConnectionState::Waiting;
            } else {
                state.connection = ConnectionState::Closed;
            }
            state.worker_status = WorkerStatus::Disconnected {
                desired_muted: match state.worker_status {
                    WorkerStatus::Disconnected { desired_muted }
                    | WorkerStatus::SecurelyConnected { desired_muted, .. } => desired_muted,
                },
            };
        }

        fn fail_attempt(&self, error: WorkerError) {
            let mut state = self.0.lock().unwrap();
            state.connection = ConnectionState::Failed;
            state.worker_error = Some(error);
            state.worker_status = WorkerStatus::Disconnected {
                desired_muted: match state.worker_status {
                    WorkerStatus::Disconnected { desired_muted }
                    | WorkerStatus::SecurelyConnected { desired_muted, .. } => desired_muted,
                },
            };
        }

        fn secure_queries(&self) -> usize {
            self.0.lock().unwrap().secure_queries
        }

        fn pushed_samples(&self) -> Vec<f32> {
            self.0.lock().unwrap().pushed_samples.clone()
        }

        fn mute_requests(&self) -> Vec<bool> {
            self.0.lock().unwrap().mute_requests.clone()
        }

        fn fail_media(&self, error: WorkerError) {
            let mut state = self.0.lock().unwrap();
            state.push_error = Some(error);
            state.mute_error = Some(error);
        }

        fn shutdowns(&self) -> usize {
            self.0.lock().unwrap().shutdowns
        }

        fn publish(&self, event: WorkerEvent) {
            self.0.lock().unwrap().events.push(event);
        }

        fn fail_shutdown(&self, error: WorkerError) {
            self.0.lock().unwrap().shutdown_result = Err(error);
        }
    }

    struct FakeWorker(Arc<Mutex<FakeState>>);

    impl WorkerPort for FakeWorker {
        fn begin_minter(&mut self) -> Result<(), DirectError> {
            let mut state = self.0.lock().unwrap();
            state.leave_call()?;
            state.activations += 1;
            state.attempt_id += 1;
            state.network_changed = false;
            let result = state
                .activation_results
                .pop_front()
                .expect("fake activation result");
            if result == Err(DirectError::SecurelyConnected) {
                return Err(DirectError::SecurelyConnected);
            }
            if result.is_ok() {
                state.connection = ConnectionState::Waiting;
                state.worker_error = None;
            }
            state.activated = Some(Activated::Minted(result));
            Ok(())
        }

        fn begin_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError> {
            let mut state = self.0.lock().unwrap();
            state
                .leave_call()
                .map_err(|_| RuntimeJoinError::SecurelyConnected)?;
            state.join_activations += 1;
            state.join_targets.push(uri.to_owned());
            state.attempt_id += 1;
            let result = state.join_results.pop_front().expect("fake join result");
            if result == Err(RuntimeJoinError::SecurelyConnected) {
                return result;
            }
            state.connection = if result.is_ok() {
                state.worker_error = None;
                ConnectionState::Waiting
            } else {
                ConnectionState::Idle
            };
            let route_absent = result.is_err() && state.route_absent;
            state.activated = Some(Activated::Joined {
                result,
                route_absent,
            });
            Ok(())
        }

        fn begin_reply(&mut self, uri: &str) -> Result<(), RuntimeJoinError> {
            let mut state = self.0.lock().unwrap();
            state
                .leave_call()
                .map_err(|_| RuntimeJoinError::SecurelyConnected)?;
            state.reply_targets.push(uri.to_owned());
            state.attempt_id += 1;
            state.connection = ConnectionState::Waiting;
            state.contacted = false;
            state.network_changed = false;
            let code = format!("{FAKE_REPLY}{}", state.reply_targets.len());
            state.activated = Some(Activated::Replied(Ok((code, Instant::now()))));
            Ok(())
        }

        fn poll_activation(&mut self) -> Option<Activated> {
            let mut state = self.0.lock().unwrap();
            if state.hold_activation {
                return None;
            }
            state.activated.take()
        }

        fn accept_reply(&mut self, code: &str) -> Result<u64, ReplyError> {
            let mut state = self.0.lock().unwrap();
            state.pasted.push(code.to_owned());
            let attempt_id = state.attempt_id;
            if state.paste_fails_at_once {
                state.attempt_id += 1;
            }
            state.paste_result.map(|()| attempt_id)
        }

        fn retire_role(&mut self) {
            let mut state = self.0.lock().unwrap();
            state.retirements += 1;
            state.activated = None;
            state.connection = ConnectionState::Idle;
            state.worker_status = WorkerStatus::Disconnected {
                desired_muted: state.worker_status.desired_muted(),
            };
        }

        fn contacted(&self) -> bool {
            self.0.lock().unwrap().contacted
        }

        fn strict_router(&self) -> bool {
            self.0.lock().unwrap().strict_router
        }

        fn network_changed(&self) -> bool {
            self.0.lock().unwrap().network_changed
        }

        fn lacks_public_address(&self) -> bool {
            self.0.lock().unwrap().lacks_public_address
        }

        fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
            let mut state = self.0.lock().unwrap();
            state.pushed_samples.extend_from_slice(samples);
            state.push_error.map_or(Ok(()), Err)
        }

        fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError> {
            let mut state = self.0.lock().unwrap();
            state.mute_requests.push(muted);
            if let Some(error) = state.mute_error {
                return Err(error);
            }
            state.worker_status = match state.worker_status {
                WorkerStatus::Disconnected { .. } => WorkerStatus::Disconnected {
                    desired_muted: muted,
                },
                WorkerStatus::SecurelyConnected {
                    peer_muted,
                    interrupted,
                    local_seat,
                    peer_seat,
                    peer_address,
                    ..
                } => WorkerStatus::SecurelyConnected {
                    desired_muted: muted,
                    peer_muted,
                    interrupted,
                    local_seat,
                    peer_seat,
                    peer_address,
                },
            };
            Ok(())
        }

        fn status(&self) -> WorkerStatus {
            self.0.lock().unwrap().worker_status
        }

        fn connection(&self) -> ConnectionState {
            self.0.lock().unwrap().connection
        }

        fn attempt_id(&self) -> u64 {
            self.0.lock().unwrap().attempt_id
        }

        fn attempt_reached_secure(&self, attempt_id: u64) -> bool {
            let mut state = self.0.lock().unwrap();
            state.secure_queries += 1;
            state.secure_attempt == Some(attempt_id)
        }

        fn worker_error(&self) -> Option<WorkerError> {
            self.0.lock().unwrap().worker_error
        }

        fn outbound_overflows(&self) -> u64 {
            self.0.lock().unwrap().outbound_overflows
        }

        fn playout_overflows(&self) -> u64 {
            self.0.lock().unwrap().playout_overflows
        }

        fn receive_errors(&self) -> u64 {
            self.0.lock().unwrap().receive_errors
        }

        fn send_failures(&self) -> u64 {
            self.0.lock().unwrap().send_failures
        }

        fn concealed(&self) -> u64 {
            12
        }

        fn playout_delay_ms(&self) -> u64 {
            13
        }

        fn drain_events(&mut self) -> Vec<WorkerEvent> {
            let mut state = self.0.lock().unwrap();
            state.drains += 1;
            std::mem::take(&mut state.events)
        }

        fn drain_diagnostics(&mut self) -> Vec<Stamped> {
            Vec::new()
        }

        fn shutdown(self: Box<Self>) -> Diagnosed<Result<(), WorkerError>> {
            let mut state = self.0.lock().unwrap();
            state.shutdowns += 1;
            state.shutdown_result.into()
        }
    }

    struct FakeRecoveryState {
        now: Instant,
        samples: VecDeque<u32>,
    }

    #[derive(Clone)]
    struct FakeRecoveryControl(Arc<Mutex<FakeRecoveryState>>);

    impl FakeRecoveryControl {
        fn advance(&self, duration: Duration) {
            self.0.lock().unwrap().now += duration;
        }
    }

    struct FakeRecovery(Arc<Mutex<FakeRecoveryState>>);

    impl RecoveryContext for FakeRecovery {
        fn now(&self) -> Instant {
            self.0.lock().unwrap().now
        }

        fn jitter_sample(&mut self) -> u32 {
            self.0
                .lock()
                .unwrap()
                .samples
                .pop_front()
                .unwrap_or(u32::MAX / 2)
        }
    }

    fn fake_session(
        activation_results: impl IntoIterator<Item = Result<String, DirectError>>,
    ) -> (DirectSession, FakeControl) {
        fake_session_with_join(activation_results, [])
    }

    fn fake_session_with_join(
        activation_results: impl IntoIterator<Item = Result<String, DirectError>>,
        join_results: impl IntoIterator<Item = Result<(), RuntimeJoinError>>,
    ) -> (DirectSession, FakeControl) {
        let (session, worker, _) = fake_session_with_recovery(activation_results, join_results, []);
        (session, worker)
    }

    fn fake_session_with_recovery(
        activation_results: impl IntoIterator<Item = Result<String, DirectError>>,
        join_results: impl IntoIterator<Item = Result<(), RuntimeJoinError>>,
        samples: impl IntoIterator<Item = u32>,
    ) -> (DirectSession, FakeControl, FakeRecoveryControl) {
        let state = Arc::new(Mutex::new(FakeState {
            activation_results: activation_results.into_iter().collect(),
            join_results: join_results.into_iter().collect(),
            ..FakeState::default()
        }));
        let recovery = Arc::new(Mutex::new(FakeRecoveryState {
            now: Instant::now(),
            samples: samples.into_iter().collect(),
        }));
        (
            DirectSession::with_worker_and_recovery(
                Box::new(FakeWorker(state.clone())),
                Box::new(FakeRecovery(recovery.clone())),
            ),
            FakeControl(state),
            FakeRecoveryControl(recovery),
        )
    }

    #[test]
    fn counters_report_playback_underruns_and_worker_overflows() {
        let (mut session, fake) = fake_session([]);
        let underruns = Arc::new(AtomicU64::new(3));
        session.underruns = underruns.clone();
        {
            let mut state = fake.0.lock().unwrap();
            state.outbound_overflows = 5;
            state.playout_overflows = 7;
            state.receive_errors = 9;
            state.send_failures = 11;
        }
        underruns.fetch_add(1, Ordering::Relaxed);

        assert_eq!(
            session.counters(),
            DirectCounters {
                underruns: 4,
                outbound_overflows: 5,
                playout_overflows: 7,
                receive_errors: 9,
                send_failures: 11,
                concealed: 12,
                playout_delay_ms: 13,
            }
        );
    }

    #[test]
    fn repeated_mint_returns_the_exact_cached_link_after_one_activation() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);

        let first = session.mint().unwrap().unwrap();
        let repeated = session.mint().unwrap().unwrap();

        assert_eq!(first, FAKE_URI);
        assert_eq!(repeated, first);
        assert_eq!(fake.activations(), 1);
    }

    #[test]
    fn invalid_join_after_mint_preserves_the_exact_cached_link_and_worker_counts() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);
        let minted = session.mint().unwrap().unwrap();
        let drains = fake.drains();

        assert_eq!(
            session.validate_join("not a capability"),
            Err(SessionJoinError::InvalidCapability)
        );
        assert_eq!(
            session.join("not a capability"),
            Err(SessionJoinError::InvalidCapability)
        );
        assert_eq!(session.mint().unwrap().unwrap(), minted);
        assert_eq!(fake.activations(), 1);
        assert_eq!(
            fake.drains(),
            drains,
            "validation and mint are observation-only"
        );
        assert_eq!(fake.join_activations(), 0);
        assert_eq!(
            session.status(),
            DirectStatus::Listening {
                desired_muted: false
            }
        );
    }

    #[test]
    fn valid_minter_to_joiner_clears_the_cache_and_activates_once() {
        let replacement_uri = "resonance://join/new-private-test-capability";
        let (mut session, fake) = fake_session_with_join(
            [Ok(FAKE_URI.to_owned()), Ok(replacement_uri.to_owned())],
            [Ok(())],
        );
        session.mint().unwrap();
        let drains = fake.drains();

        session.validate_join(VALID_URI).unwrap();
        assert_eq!(fake.drains(), drains, "validation is observation-only");
        session.join(VALID_URI).unwrap();

        assert_eq!(fake.join_activations(), 1);
        assert_eq!(fake.join_targets(), [VALID_URI]);
        assert_eq!(
            session.status(),
            DirectStatus::Connecting {
                desired_muted: false
            }
        );
        assert_eq!(session.mint().unwrap().unwrap(), replacement_uri);
        assert_eq!(fake.activations(), 2, "the old minter cache was retired");
    }

    #[test]
    fn disconnected_joiner_replacement_delegates_the_exact_second_target() {
        let second =
            Capability::mint_test([std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7002)])
                .unwrap()
                .to_uri();
        let (mut session, fake) = fake_session_with_join([], [Ok(()), Ok(())]);

        session.join(VALID_URI).unwrap();
        session.join(&second).unwrap();

        assert_eq!(fake.join_targets(), [VALID_URI, second.as_str()]);
        let ApplicationRole::Joiner(joiner) = &session.role else {
            panic!("replacement joiner target must remain active")
        };
        assert_eq!(joiner.target.to_uri(), second);
        assert_eq!(
            session.status(),
            DirectStatus::Connecting {
                desired_muted: false
            }
        );
    }

    #[test]
    fn connected_join_is_disabled_without_worker_activation() {
        let (mut session, fake) = fake_session_with_join([Ok(FAKE_URI.to_owned())], []);
        session.mint().unwrap();
        fake.set_status(WorkerStatus::SecurelyConnected {
            desired_muted: false,
            peer_muted: false,
            interrupted: false,
            local_seat: DirectSeat::Zero,
            peer_seat: DirectSeat::One,
            peer_address: PEER_ADDRESS,
        });

        assert_eq!(
            session.validate_join(VALID_URI),
            Err(SessionJoinError::SecurelyConnected)
        );
        assert_eq!(
            session.join(VALID_URI),
            Err(SessionJoinError::SecurelyConnected)
        );
        assert_eq!(fake.join_activations(), 0);
        assert_eq!(session.mint().unwrap_err(), MintError::SecurelyConnected);
    }

    #[test]
    fn secure_refusal_after_stale_join_validation_restores_exact_minter_authority() {
        let (mut session, fake) = fake_session_with_join(
            [Ok(FAKE_URI.to_owned())],
            [Err(RuntimeJoinError::SecurelyConnected)],
        );
        let original = session.mint().unwrap().unwrap();

        session.validate_join(VALID_URI).unwrap();
        assert_eq!(
            session.join(VALID_URI),
            Err(SessionJoinError::SecurelyConnected)
        );

        assert!(matches!(session.role, ApplicationRole::Minter(_)));
        assert_eq!(session.cached_uri.as_deref(), Some(original.as_str()));
        assert_eq!(session.mint().unwrap().unwrap(), original);
        assert_eq!(fake.activations(), 1);
        assert_eq!(fake.join_activations(), 1);
    }

    #[test]
    fn secure_mint_refusal_restores_the_existing_joiner_role() {
        let (mut session, fake) =
            fake_session_with_join([Err(DirectError::SecurelyConnected)], [Ok(())]);
        session.join(VALID_URI).unwrap();

        assert_eq!(session.mint(), Err(MintError::SecurelyConnected));

        let ApplicationRole::Joiner(joiner) = &session.role else {
            panic!("secure refusal must restore the joiner")
        };
        assert_eq!(joiner.target.to_uri(), VALID_URI);
        assert_eq!(session.cached_uri, None);
        assert_eq!(fake.activations(), 1);
        assert_eq!(fake.join_activations(), 1);
    }

    #[test]
    fn accepted_valid_busy_target_is_a_policy_state_not_a_request_error() {
        let (mut session, fake) = fake_session_with_join([], [Err(RuntimeJoinError::Busy)]);

        assert!(session.join(VALID_URI).is_ok());
        assert_eq!(
            session.status(),
            DirectStatus::Redialling {
                desired_muted: false,
            }
        );
        assert_eq!(fake.join_activations(), 1);
        assert_eq!(fake.join_targets(), [VALID_URI]);
    }

    #[test]
    fn retry_backoff_doubles_to_five_seconds_and_jitter_stays_within_twenty_percent() {
        let now = Instant::now();
        let mut backoff = RetryBackoff::new();
        for base in [
            Duration::from_millis(250),
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(5),
            Duration::from_secs(5),
        ] {
            assert_eq!(backoff.next, base);
            let minimum = base.saturating_mul(4) / 5;
            let maximum = base.saturating_mul(6) / 5;
            assert_eq!(jittered(base, 0), minimum);
            assert_eq!(jittered(base, u32::MAX), maximum);
            assert_eq!(backoff.schedule(now, 0) - now, minimum);
        }
        backoff.reset();
        assert_eq!(backoff.next, Duration::from_millis(250));
    }

    #[test]
    fn initial_join_failures_project_typed_terminal_statuses() {
        for (activation, expected) in [
            (
                RuntimeJoinError::Unreachable,
                DirectStatus::Unreachable {
                    desired_muted: false,
                },
            ),
            (
                RuntimeJoinError::TimedOut,
                DirectStatus::TimedOut {
                    desired_muted: false,
                },
            ),
            (
                RuntimeJoinError::Full,
                DirectStatus::RoomFull {
                    desired_muted: false,
                },
            ),
            (
                RuntimeJoinError::Rejected(crate::net::direct::RejectReason::MalformedSdp),
                DirectStatus::Rejected {
                    desired_muted: false,
                },
            ),
            (
                RuntimeJoinError::Setup,
                DirectStatus::Rejected {
                    desired_muted: false,
                },
            ),
        ] {
            let (mut session, fake, clock) = fake_session_with_recovery([], [Err(activation)], [0]);

            session.join(VALID_URI).unwrap();
            assert_eq!(session.status(), expected);
            clock.advance(Duration::from_secs(30));
            assert_eq!(session.status(), expected);
            assert_eq!(fake.join_activations(), 1);
        }
    }

    #[test]
    fn busy_redial_uses_fresh_attempts_after_each_controlled_deadline() {
        let (mut session, fake, clock) = fake_session_with_recovery(
            [],
            [
                Err(RuntimeJoinError::Busy),
                Err(RuntimeJoinError::Busy),
                Ok(()),
            ],
            [0, 0],
        );
        session.join(VALID_URI).unwrap();

        clock.advance(Duration::from_millis(199));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        assert_eq!(fake.join_activations(), 1);
        assert_eq!(fake.secure_queries(), 0);

        clock.advance(Duration::from_millis(1));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        assert_eq!(fake.join_activations(), 2);
        clock.advance(Duration::from_millis(399));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        assert_eq!(fake.join_activations(), 2);

        clock.advance(Duration::from_millis(1));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        assert_eq!(fake.join_activations(), 3);
        assert_eq!(fake.join_targets(), [VALID_URI, VALID_URI, VALID_URI]);
        assert_eq!(fake.secure_queries(), 0);
    }

    #[test]
    fn target_replacement_resets_backoff_before_redialling_the_new_link() {
        let second =
            Capability::mint_test([std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7004)])
                .unwrap()
                .to_uri();
        let (mut session, fake, clock) = fake_session_with_recovery(
            [],
            [
                Err(RuntimeJoinError::Busy),
                Err(RuntimeJoinError::Busy),
                Err(RuntimeJoinError::Busy),
                Ok(()),
            ],
            [0, 0, 0],
        );
        session.join(VALID_URI).unwrap();
        clock.advance(Duration::from_millis(200));
        session.status();
        assert_eq!(fake.join_activations(), 2);

        session.join(&second).unwrap();
        clock.advance(Duration::from_millis(199));
        session.status();
        assert_eq!(fake.join_activations(), 3);
        clock.advance(Duration::from_millis(1));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));

        assert_eq!(fake.join_activations(), 4);
        assert_eq!(
            fake.join_targets(),
            [VALID_URI, VALID_URI, second.as_str(), second.as_str()]
        );
    }

    #[test]
    fn missed_secure_ready_is_used_only_to_detect_rapid_joiner_and_minter_loss() {
        let (mut joiner, joiner_worker, _) = fake_session_with_recovery([], [Ok(())], [0]);
        joiner.join(VALID_URI).unwrap();
        assert!(matches!(joiner.status(), DirectStatus::Connecting { .. }));
        assert_eq!(joiner_worker.secure_queries(), 0);

        joiner_worker.lose_after_unobserved_secure(false);
        assert!(matches!(joiner.status(), DirectStatus::Redialling { .. }));
        assert_eq!(joiner_worker.secure_queries(), 1);

        let (mut minter, minter_worker, _) =
            fake_session_with_recovery([Ok(FAKE_URI.to_owned())], [], []);
        let original = minter.mint().unwrap().unwrap();
        assert!(matches!(minter.status(), DirectStatus::Listening { .. }));
        assert_eq!(minter_worker.secure_queries(), 0);

        minter_worker.lose_after_unobserved_secure(true);
        assert!(matches!(minter.status(), DirectStatus::Relistening { .. }));
        assert_eq!(minter_worker.secure_queries(), 1);
        assert_eq!(minter.mint().unwrap().unwrap(), original);
    }

    #[test]
    fn recovery_retries_unreachable_and_timeout_then_stops_on_connected_full() {
        let (mut session, fake, clock) = fake_session_with_recovery(
            [],
            [
                Ok(()),
                Err(RuntimeJoinError::Unreachable),
                Err(RuntimeJoinError::TimedOut),
                Ok(()),
                Err(RuntimeJoinError::Full),
            ],
            [0, 0, 0, 0],
        );
        session.join(VALID_URI).unwrap();
        fake.set_status(WorkerStatus::SecurelyConnected {
            desired_muted: false,
            peer_muted: false,
            interrupted: false,
            local_seat: DirectSeat::One,
            peer_seat: DirectSeat::Zero,
            peer_address: PEER_ADDRESS,
        });
        assert!(matches!(
            session.status(),
            DirectStatus::SecurelyConnected { .. }
        ));

        fake.set_status(WorkerStatus::Disconnected {
            desired_muted: false,
        });
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        clock.advance(Duration::from_millis(200));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        clock.advance(Duration::from_millis(400));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        clock.advance(Duration::from_millis(800));
        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));

        fake.set_status(WorkerStatus::SecurelyConnected {
            desired_muted: false,
            peer_muted: false,
            interrupted: false,
            local_seat: DirectSeat::One,
            peer_seat: DirectSeat::Zero,
            peer_address: PEER_ADDRESS,
        });
        session.status();
        fake.set_status(WorkerStatus::Disconnected {
            desired_muted: false,
        });
        session.status();
        clock.advance(Duration::from_millis(200));
        assert!(matches!(session.status(), DirectStatus::RoomFull { .. }));
        clock.advance(Duration::from_secs(30));
        assert!(matches!(session.status(), DirectStatus::RoomFull { .. }));
        assert_eq!(fake.join_activations(), 5);
    }

    #[test]
    fn busy_retry_failure_before_secure_readiness_schedules_a_fresh_attempt() {
        for category in [
            super::super::runtime::WorkerErrorCategory::Timeout,
            super::super::runtime::WorkerErrorCategory::Engine,
        ] {
            let (mut session, fake, clock) = fake_session_with_recovery(
                [],
                [Err(RuntimeJoinError::Busy), Ok(()), Ok(())],
                [0, 0],
            );
            session.join(VALID_URI).unwrap();
            clock.advance(Duration::from_millis(200));
            assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
            assert_eq!(fake.join_activations(), 2);

            fake.fail_attempt(WorkerError {
                category,
                message: "pre-ready redial failed",
                errno: None,
            });
            assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
            assert_eq!(fake.join_activations(), 2);

            clock.advance(Duration::from_millis(399));
            assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
            assert_eq!(fake.join_activations(), 2);
            clock.advance(Duration::from_millis(1));
            assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
            assert_eq!(fake.join_activations(), 3);
            assert_eq!(fake.join_targets(), [VALID_URI, VALID_URI, VALID_URI]);
        }
    }

    #[test]
    fn initial_async_readiness_timeout_stops_without_redial() {
        let (mut session, fake, clock) = fake_session_with_recovery([], [Ok(())], [0]);
        session.join(VALID_URI).unwrap();
        fake.fail_attempt(WorkerError {
            category: super::super::runtime::WorkerErrorCategory::Timeout,
            message: "direct secure readiness timed out",
            errno: None,
        });

        assert!(matches!(session.status(), DirectStatus::TimedOut { .. }));
        clock.advance(Duration::from_secs(30));
        assert!(matches!(session.status(), DirectStatus::TimedOut { .. }));
        assert_eq!(fake.join_activations(), 1);
    }

    #[test]
    fn busy_valid_join_is_destructive_but_the_joiner_role_is_reusable() {
        let second =
            Capability::mint_test([std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7003)])
                .unwrap()
                .to_uri();
        let (mut session, fake) = fake_session_with_join(
            [Ok(FAKE_URI.to_owned())],
            [Err(RuntimeJoinError::Busy), Ok(())],
        );
        session.mint().unwrap();

        session.join(VALID_URI).unwrap();
        assert_eq!(
            session.status(),
            DirectStatus::Redialling {
                desired_muted: false
            }
        );
        let ApplicationRole::Joiner(joiner) = &session.role else {
            panic!("accepted join must retain its target")
        };
        assert_eq!(joiner.target.to_uri(), VALID_URI);
        session.join(&second).unwrap();

        assert_eq!(fake.join_targets(), [VALID_URI, second.as_str()]);
        assert_eq!(fake.activations(), 1);
        assert_eq!(fake.join_activations(), 2);
    }

    #[test]
    fn mint_from_a_disconnected_joiner_becomes_idle_on_activation_failure() {
        let replacement_uri = "resonance://join/replacement-private-test-capability";
        let (mut session, fake) = fake_session_with_join(
            [
                Err(DirectError::Configuration),
                Ok(replacement_uri.to_owned()),
            ],
            [Ok(())],
        );
        session.join(VALID_URI).unwrap();

        assert_eq!(
            session.mint(),
            Err(MintError::Activation(DirectError::Configuration))
        );
        assert_eq!(
            session.status(),
            DirectStatus::Idle {
                desired_muted: false
            }
        );
        assert_eq!(session.mint().unwrap().unwrap(), replacement_uri);
        assert_eq!(fake.activations(), 2);
    }

    #[test]
    fn secure_joiner_projects_securely_connected_without_exposing_its_target() {
        let (mut session, fake) = fake_session_with_join([], [Ok(())]);
        session.join(VALID_URI).unwrap();
        fake.set_status(WorkerStatus::SecurelyConnected {
            desired_muted: true,
            peer_muted: false,
            interrupted: false,
            local_seat: DirectSeat::One,
            peer_seat: DirectSeat::Zero,
            peer_address: PEER_ADDRESS,
        });

        let status = session.status();
        assert_eq!(
            status,
            DirectStatus::SecurelyConnected {
                desired_muted: true,
                peer_muted: false,
                interrupted: false,
                local_seat: DirectSeat::One,
                peer_seat: DirectSeat::Zero,
                peer_address: PEER_ADDRESS,
            }
        );
        for diagnostic in [
            format!("{status:?}"),
            format!("{session:?}"),
            format!("{:?}", SessionJoinError::Activation(RuntimeJoinError::Busy)),
            SessionJoinError::Activation(RuntimeJoinError::Busy).to_string(),
        ] {
            assert!(!diagnostic.contains(VALID_URI));
        }
    }

    #[test]
    fn failed_mint_stays_idle_and_can_retry() {
        let (mut session, fake) =
            fake_session([Err(DirectError::Configuration), Ok(FAKE_URI.to_owned())]);

        assert_eq!(
            session.mint(),
            Err(MintError::Activation(DirectError::Configuration))
        );
        assert_eq!(
            session.status(),
            DirectStatus::Idle {
                desired_muted: false,
            }
        );
        assert_eq!(session.mint().unwrap().unwrap(), FAKE_URI);
        assert_eq!(
            session.status(),
            DirectStatus::Listening {
                desired_muted: false,
            }
        );
        assert_eq!(fake.activations(), 2);
    }

    #[test]
    fn connected_status_disables_and_refuses_mint_without_activation() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);
        session.mint().unwrap();
        fake.set_status(WorkerStatus::SecurelyConnected {
            desired_muted: false,
            peer_muted: false,
            interrupted: false,
            local_seat: DirectSeat::Zero,
            peer_seat: DirectSeat::One,
            peer_address: PEER_ADDRESS,
        });

        assert!(!session.status().mint_enabled());
        assert_eq!(session.mint(), Err(MintError::SecurelyConnected));
        assert_eq!(fake.activations(), 1);
    }

    #[test]
    fn status_is_secret_free_drains_events_and_exposes_seats_only_when_connected() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);
        fake.set_status(WorkerStatus::Disconnected {
            desired_muted: true,
        });
        let drains = fake.drains();
        assert_eq!(
            session.status(),
            DirectStatus::Idle {
                desired_muted: true,
            }
        );
        assert_eq!(fake.drains(), drains + 1);
        session.mint().unwrap();
        assert_eq!(
            session.status(),
            DirectStatus::Listening {
                desired_muted: true,
            }
        );

        fake.set_status(WorkerStatus::SecurelyConnected {
            desired_muted: true,
            peer_muted: true,
            interrupted: false,
            local_seat: DirectSeat::Zero,
            peer_seat: DirectSeat::One,
            peer_address: PEER_ADDRESS,
        });
        let connected = session.status();
        let DirectStatus::SecurelyConnected {
            desired_muted,
            peer_muted,
            local_seat,
            peer_seat,
            peer_address,
            ..
        } = connected
        else {
            panic!("connected status expected")
        };

        assert!(desired_muted);
        assert!(peer_muted);
        assert_eq!((local_seat.as_u8(), peer_seat.as_u8()), (0, 1));
        assert_eq!(peer_address, PEER_ADDRESS);
        assert_eq!(fake.drains(), drains + 3);
        for diagnostic in [
            format!("{connected:?}"),
            format!("{session:?}"),
            format!("{:?}", MintError::Activation(DirectError::Configuration)),
            MintError::Activation(DirectError::Configuration).to_string(),
        ] {
            assert!(!diagnostic.contains(FAKE_URI));
        }
    }

    #[test]
    fn status_keeps_drained_worker_events_until_the_frontend_takes_them() {
        let (mut session, fake) = fake_session([]);
        let ready = WorkerEvent::SecureReady {
            attempt_id: 4,
            local_seat: 0,
            peer_seat: 1,
            peer_muted: false,
        };
        let closed = WorkerEvent::Closed { attempt_id: 4 };

        fake.publish(ready);
        session.status();
        fake.publish(closed);
        session.status();

        assert_eq!(session.drain_events(), [ready, closed]);
        assert!(session.drain_events().is_empty());
    }

    #[test]
    fn media_and_worker_lifetime_mute_are_forwarded_while_idle() {
        let (mut session, fake) = fake_session([]);

        session.push_samples(&[0.25, -0.5]).unwrap();
        session.set_muted(true).unwrap();
        session.set_muted(false).unwrap();

        assert_eq!(fake.pushed_samples(), [0.25, -0.5]);
        assert_eq!(fake.mute_requests(), [true, false]);
        assert_eq!(
            session.status(),
            DirectStatus::Idle {
                desired_muted: false,
            }
        );
    }

    #[test]
    fn media_methods_preserve_worker_errors() {
        let (mut session, fake) = fake_session([]);
        let error = WorkerError {
            category: super::super::runtime::WorkerErrorCategory::Protocol,
            message: "private worker failure",
            errno: None,
        };
        fake.fail_media(error);

        assert_eq!(session.push_samples(&[0.5]), Err(error));
        assert_eq!(session.set_muted(true), Err(error));
    }

    #[test]
    fn explicit_shutdown_cleans_up_once_and_preserves_the_worker_error() {
        let (session, fake) = fake_session([]);
        let worker_error = WorkerError {
            category: super::super::runtime::WorkerErrorCategory::Io,
            message: "direct datagram I/O failed",
            errno: None,
        };
        fake.fail_shutdown(worker_error);

        assert_eq!(session.shutdown().value, Err(worker_error));
        assert_eq!(fake.shutdowns(), 1);
    }

    #[test]
    fn real_loopback_minter_reuses_one_listener_across_connection_and_peer_loss() {
        let mut session = DirectSession::new(session_input(), Arc::new(AtomicU64::new(0))).unwrap();
        assert_eq!(
            session.status(),
            DirectStatus::Idle {
                desired_muted: false,
            }
        );

        assert_eq!(session.mint(), Ok(None));
        wait_for(|| {
            session.status();
            session.link().is_some()
        });
        let original = session.link().unwrap().to_owned();
        let endpoint = Capability::parse(&original).unwrap().endpoints()[0];
        assert_eq!(session.mint().unwrap().unwrap(), original);
        assert_eq!(
            session.status(),
            DirectStatus::Listening {
                desired_muted: false,
            }
        );
        drop(
            TcpStream::connect_timeout(&endpoint.into(), Duration::from_millis(100))
                .expect("original listener must remain open after cached mint"),
        );

        let joiner = join_with_retry(&original);
        wait_for(|| {
            matches!(session.status(), DirectStatus::SecurelyConnected { .. })
                && joiner.connection() == ConnectionState::SecureReady
        });
        let DirectStatus::SecurelyConnected {
            desired_muted,
            peer_muted,
            local_seat,
            peer_seat,
            peer_address,
            ..
        } = session.status()
        else {
            panic!("secure status expected")
        };
        assert!(!desired_muted);
        assert!(!peer_muted);
        assert_eq!((local_seat, peer_seat), (DirectSeat::Zero, DirectSeat::One));
        assert!(peer_address.ip().is_loopback());
        assert!(!session.status().mint_enabled());
        assert_eq!(session.mint(), Err(MintError::SecurelyConnected));

        joiner.shutdown().value.unwrap();
        wait_for(|| {
            session.status()
                == DirectStatus::Relistening {
                    desired_muted: false,
                }
        });
        assert_eq!(session.mint().unwrap().unwrap(), original);

        let Diagnosed { value, diagnostics } = session.shutdown();
        value.unwrap();
        assert_eq!(
            diagnostics.last().map(|stamped| &stamped.diagnostic),
            Some(&Diagnostic::WorkerExit(WorkerExit::Shutdown))
        );
        assert!(
            TcpStream::connect_timeout(&endpoint.into(), Duration::from_millis(100)).is_err(),
            "original listener survived session shutdown"
        );
    }

    fn join_with_retry(uri: &str) -> DirectHandle {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match join_loopback(session_input(), uri) {
                Ok(joiner) => return joiner,
                Err(JoinError::Setup) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("loopback join failed: {error}"),
            }
        }
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(Instant::now() < deadline, "condition missed local deadline");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn session_input() -> SessionInput {
        let core = live_core(48_000, 2, 12_000, 1, 1);
        SessionInput {
            stun_servers: Vec::new(),
            local_addresses: vec![Ipv4Addr::LOCALHOST].into(),
            capture_rate: 48_000,
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout: core.playout,
            reset: core.reset,
            playout_overflows: Arc::new(AtomicU64::new(0)),
        }
    }

    const MUTED: bool = false;

    fn guest_without_direct_route() -> (DirectSession, FakeControl, FakeRecoveryControl) {
        let (mut session, fake, clock) =
            fake_session_with_recovery([], [Err(RuntimeJoinError::TimedOut)], []);
        fake.0.lock().unwrap().route_absent = true;
        session.join(VALID_URI).unwrap();
        (session, fake, clock)
    }

    fn call(interrupted: bool, local_seat: DirectSeat) -> WorkerStatus {
        let peer_seat = match local_seat {
            DirectSeat::Zero => DirectSeat::One,
            DirectSeat::One => DirectSeat::Zero,
        };
        WorkerStatus::SecurelyConnected {
            desired_muted: MUTED,
            peer_muted: false,
            interrupted,
            local_seat,
            peer_seat,
            peer_address: PEER_ADDRESS,
        }
    }

    fn reason(session: &DirectSession) -> Option<ReplyReason> {
        session.pending_reply().map(|reply| reply.reason)
    }

    fn code(session: &DirectSession) -> Option<&str> {
        session.pending_reply().map(|reply| reply.code.as_str())
    }

    #[test]
    fn slow_mints_and_joins_report_progress_and_ignore_superseded_work() {
        let (mut session, fake) = fake_session_with_join([Ok(FAKE_URI.to_owned())], [Ok(())]);
        fake.0.lock().unwrap().hold_activation = true;

        assert_eq!(session.mint(), Ok(None));
        assert_eq!(
            session.status(),
            DirectStatus::PreparingLink {
                desired_muted: MUTED
            }
        );
        session.join(VALID_URI).unwrap();
        assert!(matches!(session.status(), DirectStatus::Connecting { .. }));
        assert_eq!(session.link(), None);

        fake.0.lock().unwrap().hold_activation = false;
        assert!(matches!(session.status(), DirectStatus::Connecting { .. }));
        assert_eq!(session.link(), None);
    }

    #[test]
    fn a_mint_that_fails_later_returns_to_idle_with_a_notice() {
        let (mut session, fake) = fake_session([Err(DirectError::Configuration)]);
        fake.0.lock().unwrap().hold_activation = true;
        assert_eq!(session.mint(), Ok(None));
        fake.0.lock().unwrap().hold_activation = false;

        assert!(matches!(session.status(), DirectStatus::Idle { .. }));
        assert_eq!(session.take_notice(), Some(Notice::LinkFailed));
        assert_eq!(session.take_notice(), None);
    }

    #[test]
    fn a_guest_without_a_direct_route_gets_a_code_and_then_a_call() {
        let (mut session, fake, _) = guest_without_direct_route();

        assert_eq!(fake.0.lock().unwrap().reply_targets, [VALID_URI]);
        assert!(matches!(
            session.status(),
            DirectStatus::AwaitingPaste { .. }
        ));
        assert!(code(&session).unwrap().ends_with("code-1"));
        assert_eq!(reason(&session), Some(ReplyReason::NoDirectRoute));

        fake.0.lock().unwrap().contacted = true;
        assert!(matches!(session.status(), DirectStatus::Connecting { .. }));
        fake.set_status(call(false, DirectSeat::One));
        assert!(matches!(
            session.status(),
            DirectStatus::SecurelyConnected { .. }
        ));
        assert_eq!(code(&session), None);
    }

    #[test]
    fn an_automatic_redial_never_turns_into_a_reply_code() {
        let (mut session, fake, clock) = fake_session_with_recovery(
            [],
            [Ok(()), Err(RuntimeJoinError::Unreachable), Ok(())],
            [0, 0],
        );
        session.join(VALID_URI).unwrap();
        fake.set_status(call(false, DirectSeat::One));
        session.status();
        fake.0.lock().unwrap().route_absent = true;
        fake.set_status(WorkerStatus::Disconnected {
            desired_muted: MUTED,
        });
        session.status();
        clock.advance(Duration::from_millis(200));

        assert!(matches!(session.status(), DirectStatus::Redialling { .. }));
        assert!(fake.0.lock().unwrap().reply_targets.is_empty());
    }

    #[test]
    fn a_failed_contact_gives_a_new_code_and_an_unused_one_expires() {
        let (mut session, fake, clock) = guest_without_direct_route();
        let failure = WorkerError {
            category: super::super::runtime::WorkerErrorCategory::Timeout,
            message: "direct secure readiness timed out",
            errno: None,
        };

        fake.0.lock().unwrap().contacted = true;
        session.status();
        assert_eq!(code(&session), None, "a code in use is not offered again");
        fake.fail_attempt(failure);
        session.status();
        assert!(code(&session).unwrap().ends_with("code-2"));
        assert_eq!(reason(&session), Some(ReplyReason::ConnectionFailed));
        assert_eq!(fake.join_activations(), 1);

        clock.advance(Duration::from_secs(1));
        fake.fail_attempt(failure);
        assert!(matches!(session.status(), DirectStatus::TimedOut { .. }));
        assert_eq!(
            fake.0.lock().unwrap().retirements,
            1,
            "an expected ending must not become a shutdown error"
        );
        assert_eq!(session.take_notice(), Some(Notice::NobodyConnected));
        assert_eq!(code(&session), None);
        assert_eq!(fake.0.lock().unwrap().reply_targets.len(), 2);
    }

    #[test]
    fn a_guest_whose_network_changes_while_cut_off_gets_a_new_code_for_the_same_link() {
        let (mut session, fake, clock) = guest_without_direct_route();
        fake.set_status(call(false, DirectSeat::One));
        session.status();

        fake.0.lock().unwrap().network_changed = true;
        for _ in 0..5 {
            clock.advance(NETWORK_SETTLES_AFTER);
            session.status();
        }
        assert_eq!(code(&session), None, "a healthy call is left alone");

        fake.set_status(call(true, DirectSeat::One));
        clock.advance(NETWORK_CHECK_INTERVAL);
        session.status();
        fake.0.lock().unwrap().network_changed = false;
        clock.advance(NETWORK_SETTLES_AFTER);
        session.status();
        fake.0.lock().unwrap().network_changed = true;
        clock.advance(NETWORK_CHECK_INTERVAL);
        session.status();
        assert_eq!(code(&session), None, "a brief change is ignored");

        clock.advance(NETWORK_SETTLES_AFTER);
        assert!(matches!(
            session.status(),
            DirectStatus::AwaitingPaste { .. }
        ));
        assert_eq!(reason(&session), Some(ReplyReason::NetworkChanged));
        assert_eq!(fake.0.lock().unwrap().reply_targets, [VALID_URI, VALID_URI]);
    }

    #[test]
    fn a_reply_code_call_that_ends_stays_ended() {
        let (mut session, fake, clock) = guest_without_direct_route();
        fake.set_status(call(false, DirectSeat::One));
        session.status();

        fake.set_status(WorkerStatus::Disconnected {
            desired_muted: MUTED,
        });

        for _ in 0..3 {
            assert!(matches!(session.status(), DirectStatus::CallEnded { .. }));
            clock.advance(Duration::from_secs(30));
        }
        assert_eq!(fake.join_activations(), 1);
        assert_eq!(fake.0.lock().unwrap().reply_targets.len(), 1);
    }

    #[test]
    fn cancelling_a_reply_code_returns_to_idle() {
        let (mut session, fake, _) = guest_without_direct_route();

        session.cancel_join();

        assert!(matches!(session.status(), DirectStatus::Idle { .. }));
        assert_eq!(code(&session), None);
        assert!(fake.0.lock().unwrap().retirements > 0);
    }

    #[test]
    fn a_host_sees_a_pasted_code_connect_or_fail_and_can_try_again() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);
        session.mint().unwrap();
        fake.0.lock().unwrap().paste_result = Err(ReplyError::Invalid);
        assert_eq!(session.accept_reply("wrong"), Err(ReplyError::Invalid));
        assert!(matches!(session.status(), DirectStatus::Listening { .. }));

        fake.0.lock().unwrap().paste_result = Ok(());
        session.accept_reply("right").unwrap();
        assert!(matches!(session.status(), DirectStatus::Connecting { .. }));
        fake.0.lock().unwrap().attempt_id += 1;
        let failed = session.status();
        assert!(matches!(failed, DirectStatus::Listening { .. }));
        assert!(failed.reply_enabled());
        assert_eq!(session.take_notice(), Some(Notice::GuestNotReached));

        session.accept_reply("right").unwrap();
        fake.set_status(call(false, DirectSeat::Zero));
        let connected = session.status();
        assert!(matches!(connected, DirectStatus::SecurelyConnected { .. }));
        assert!(!connected.reply_enabled());
        assert_eq!(session.take_notice(), None);
    }

    #[test]
    fn a_changed_network_makes_the_link_stale_until_a_new_one_replaces_it() {
        let second = "resonance://join/second-private-test-capability";
        let (mut session, fake, clock) =
            fake_session_with_recovery([Ok(FAKE_URI.to_owned()), Ok(second.to_owned())], [], []);
        session.mint().unwrap();
        session.status();
        fake.0.lock().unwrap().network_changed = true;
        clock.advance(NETWORK_CHECK_INTERVAL);
        assert!(matches!(session.status(), DirectStatus::Listening { .. }));
        clock.advance(NETWORK_SETTLES_AFTER);

        assert!(matches!(session.status(), DirectStatus::LinkStale { .. }));
        assert_eq!(session.take_notice(), Some(Notice::LinkStale));
        clock.advance(NETWORK_CHECK_INTERVAL);
        session.status();
        assert_eq!(session.take_notice(), None, "said once");

        assert_eq!(session.mint().unwrap().as_deref(), Some(second));
        clock.advance(NETWORK_CHECK_INTERVAL);
        assert!(matches!(session.status(), DirectStatus::Listening { .. }));
    }

    #[test]
    fn an_interrupted_call_can_be_left_for_a_new_link_or_join() {
        let second = "resonance://join/second-private-test-capability";
        let (mut session, fake) =
            fake_session_with_join([Ok(FAKE_URI.to_owned()), Ok(second.to_owned())], [Ok(())]);
        session.mint().unwrap();
        fake.set_status(call(true, DirectSeat::Zero));
        let status = session.status();
        assert!(status.mint_enabled() && status.join_enabled() && status.reply_enabled());

        assert_eq!(session.mint().unwrap().as_deref(), Some(second));
        fake.set_status(call(true, DirectSeat::Zero));
        session.join(VALID_URI).unwrap();
        assert_eq!(fake.join_targets(), [VALID_URI]);
        assert!(matches!(session.status(), DirectStatus::Connecting { .. }));
    }

    #[test]
    fn real_sessions_connect_by_reply_code_and_the_host_relistens_afterwards() {
        let mut host = DirectSession::new(session_input(), Arc::new(AtomicU64::new(0))).unwrap();
        let mut guest = DirectSession::new(session_input(), Arc::new(AtomicU64::new(0))).unwrap();
        host.mint().unwrap();
        wait_for(|| {
            host.status();
            host.link().is_some()
        });
        let link = Capability::parse(host.link().unwrap()).unwrap();

        guest.role = ApplicationRole::Joiner(JoinerState::new(link, 0));
        guest.request_reply(ReplyReason::NoDirectRoute);
        wait_for(|| {
            guest.status();
            guest.pending_reply().is_some()
        });
        let code = code(&guest).unwrap().to_owned();
        host.accept_reply(&code).unwrap();
        assert!(matches!(host.status(), DirectStatus::Connecting { .. }));
        wait_for(|| {
            [host.status(), guest.status()]
                .iter()
                .all(|status| matches!(status, DirectStatus::SecurelyConnected { .. }))
        });
        assert!(guest.pending_reply().is_none());

        guest.shutdown().value.unwrap();
        wait_for(|| matches!(host.status(), DirectStatus::Relistening { .. }));
        assert!(host.status().reply_enabled());
        host.shutdown().value.unwrap();
    }

    #[test]
    fn a_call_that_recovers_first_is_never_dropped_for_a_new_code() {
        let (mut session, fake, clock) = guest_without_direct_route();
        fake.set_status(call(true, DirectSeat::One));
        session.status();
        fake.set_status(call(false, DirectSeat::One));

        session.request_reply(ReplyReason::NetworkChanged);
        clock.advance(Duration::from_secs(1));

        assert!(matches!(
            session.status(),
            DirectStatus::SecurelyConnected {
                interrupted: false,
                ..
            }
        ));
        assert_eq!(fake.0.lock().unwrap().reply_targets.len(), 1);
    }

    #[test]
    fn a_call_that_starts_and_ends_unseen_does_not_ask_for_another_code() {
        let (mut session, fake, _) = guest_without_direct_route();
        fake.0.lock().unwrap().contacted = true;

        fake.lose_after_unobserved_secure(false);

        assert!(matches!(session.status(), DirectStatus::CallEnded { .. }));
        assert_eq!(fake.0.lock().unwrap().reply_targets.len(), 1);
    }

    #[test]
    fn a_link_without_a_public_address_says_so_and_can_be_retried() {
        let second = "resonance://join/second-private-test-capability";
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned()), Ok(second.to_owned())]);
        fake.0.lock().unwrap().lacks_public_address = true;

        assert_eq!(session.mint().unwrap().as_deref(), Some(FAKE_URI));
        assert_eq!(session.take_notice(), Some(Notice::NoPublicAddress));
        assert_eq!(session.mint().unwrap().as_deref(), Some(second));
        assert_eq!(fake.activations(), 2);

        fake.0.lock().unwrap().lacks_public_address = false;
        assert_eq!(session.mint().unwrap().as_deref(), Some(second));
        assert_eq!(fake.activations(), 2);
    }

    #[test]
    fn a_paste_that_fails_before_anyone_looks_does_not_hang_on_connecting() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);
        session.mint().unwrap();
        fake.0.lock().unwrap().paste_fails_at_once = true;

        session.accept_reply("code").unwrap();

        assert!(matches!(session.status(), DirectStatus::Listening { .. }));
        assert_eq!(session.take_notice(), Some(Notice::GuestNotReached));
    }

    #[test]
    fn a_change_seen_before_a_recovery_does_not_count_towards_the_next_one() {
        let (mut session, fake, clock) = guest_without_direct_route();
        fake.0.lock().unwrap().network_changed = true;
        for interrupted in [true, false, true] {
            fake.set_status(call(interrupted, DirectSeat::One));
            clock.advance(NETWORK_SETTLES_AFTER);
            session.status();
        }

        assert_eq!(code(&session), None);
        clock.advance(NETWORK_SETTLES_AFTER);
        session.status();
        assert!(code(&session).is_some());
    }

    #[test]
    fn quitting_just_after_a_code_expires_is_not_an_error() {
        let (session, fake, _) = guest_without_direct_route();
        fake.fail_attempt(WorkerError {
            category: super::super::runtime::WorkerErrorCategory::Timeout,
            message: "direct secure readiness timed out",
            errno: None,
        });

        session.shutdown().value.unwrap();

        assert_eq!(fake.0.lock().unwrap().retirements, 1);
    }
}
