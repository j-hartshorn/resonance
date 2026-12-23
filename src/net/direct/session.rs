use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::capability::Capability;
use super::diagnostic::{Diagnosed, Stamped};
use super::runtime::{
    ConnectionState, DirectError, DirectHandle, JoinError as RuntimeJoinError, SessionInput,
    WorkerError, WorkerEvent, start_idle,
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
    Listening {
        desired_muted: bool,
    },
    Connecting {
        desired_muted: bool,
    },
    SecurelyConnected {
        desired_muted: bool,
        peer_muted: bool,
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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DirectCounters {
    pub(crate) underruns: u64,
    pub(crate) outbound_overflows: u64,
    pub(crate) playout_overflows: u64,
    pub(crate) receive_errors: u64,
    pub(crate) send_failures: u64,
}

impl DirectStatus {
    pub(crate) fn mint_enabled(self) -> bool {
        !matches!(self, Self::SecurelyConnected { .. })
    }

    pub(crate) fn join_enabled(self) -> bool {
        !matches!(self, Self::SecurelyConnected { .. })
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
        local_seat: DirectSeat,
        peer_seat: DirectSeat,
        peer_address: SocketAddr,
    },
}

trait WorkerPort {
    fn activate_minter(&mut self) -> Result<String, DirectError>;
    fn activate_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError>;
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
    fn drain_events(&mut self) -> Vec<WorkerEvent>;
    fn drain_diagnostics(&mut self) -> Vec<Stamped>;
    fn shutdown(self: Box<Self>) -> Diagnosed<Result<(), WorkerError>>;
}

struct RuntimeWorker(DirectHandle);

impl WorkerPort for RuntimeWorker {
    fn activate_minter(&mut self) -> Result<String, DirectError> {
        self.0.activate_minter().map(|minted| minted.uri())
    }

    fn activate_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError> {
        self.0.activate_joiner(uri)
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
}

enum JoinerPhase {
    Connecting,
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
    Minter(MinterState),
    Joiner(JoinerState),
}

pub(crate) struct DirectSession {
    worker: Option<Box<dyn WorkerPort>>,
    recovery: Box<dyn RecoveryContext>,
    role: ApplicationRole,
    cached_uri: Option<String>,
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
            underruns: Arc::new(AtomicU64::new(0)),
            events: Vec::new(),
        }
    }

    pub(crate) fn mint(&mut self) -> Result<String, MintError> {
        if self.worker_status().is_secure() {
            return Err(MintError::SecurelyConnected);
        }
        if let Some(uri) = &self.cached_uri {
            return Ok(uri.clone());
        }
        let old_role = std::mem::replace(&mut self.role, ApplicationRole::Idle);
        let old_cached_uri = self.cached_uri.take();
        let activation = self
            .worker
            .as_mut()
            .expect("session worker remains owned")
            .activate_minter();
        match activation {
            Ok(uri) => {
                let attempt_id = self
                    .worker
                    .as_ref()
                    .expect("session worker remains owned")
                    .attempt_id();
                self.cached_uri = Some(uri.clone());
                self.role = ApplicationRole::Minter(MinterState {
                    attempt_id,
                    connected: false,
                });
                Ok(uri)
            }
            Err(DirectError::SecurelyConnected) => {
                self.role = old_role;
                self.cached_uri = old_cached_uri;
                Err(MintError::SecurelyConnected)
            }
            Err(error) => Err(MintError::Activation(error)),
        }
    }

    pub(crate) fn validate_join(&self, uri: &str) -> Result<(), SessionJoinError> {
        Capability::parse(uri).map_err(|_| SessionJoinError::InvalidCapability)?;
        self.validate_join_status()
    }

    pub(crate) fn join(&mut self, uri: &str) -> Result<(), SessionJoinError> {
        let target = Capability::parse(uri).map_err(|_| SessionJoinError::InvalidCapability)?;
        self.validate_join_status()?;
        let old_role = std::mem::replace(&mut self.role, ApplicationRole::Idle);
        let old_cached_uri = self.cached_uri.take();
        let activation = self
            .worker
            .as_mut()
            .expect("session worker remains owned")
            .activate_joiner(uri);
        if activation == Err(RuntimeJoinError::SecurelyConnected) {
            self.role = old_role;
            self.cached_uri = old_cached_uri;
            return Err(SessionJoinError::SecurelyConnected);
        }
        let attempt_id = self
            .worker
            .as_ref()
            .expect("session worker remains owned")
            .attempt_id();
        let mut joiner = JoinerState::new(target, attempt_id);
        joiner.apply_activation(activation, false, self.recovery.as_mut());
        self.role = ApplicationRole::Joiner(joiner);
        Ok(())
    }

    fn validate_join_status(&self) -> Result<(), SessionJoinError> {
        if self.worker_status().is_secure() {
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
        let worker = self.worker.as_mut().expect("session worker remains owned");
        self.events.extend(worker.drain_events());
        let now = self.recovery.now();
        let retry_target =
            update_recovery(&mut self.role, worker.as_ref(), self.recovery.as_mut(), now);
        if let Some(target) = retry_target {
            let activation = worker.activate_joiner(&target);
            let attempt_id = worker.attempt_id();
            let ApplicationRole::Joiner(joiner) = &mut self.role else {
                unreachable!("only a joiner redials")
            };
            joiner.attempt_id = attempt_id;
            joiner.apply_activation(activation, true, self.recovery.as_mut());
        }
        project_status(&self.role, worker.status())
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
        }
    }

    pub(crate) fn shutdown(mut self) -> Diagnosed<Result<(), WorkerError>> {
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
        ApplicationRole::Idle => None,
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

fn project_status(role: &ApplicationRole, worker: WorkerStatus) -> DirectStatus {
    let desired_muted = worker.desired_muted();
    match (role, worker) {
        (
            ApplicationRole::Minter(_) | ApplicationRole::Joiner(_),
            WorkerStatus::SecurelyConnected {
                peer_muted,
                local_seat,
                peer_seat,
                peer_address,
                ..
            },
        ) => DirectStatus::SecurelyConnected {
            desired_muted,
            peer_muted,
            local_seat,
            peer_seat,
            peer_address,
        },
        (ApplicationRole::Minter(minter), WorkerStatus::Disconnected { .. }) => {
            if minter.connected {
                DirectStatus::Relistening { desired_muted }
            } else {
                DirectStatus::Listening { desired_muted }
            }
        }
        (ApplicationRole::Joiner(joiner), WorkerStatus::Disconnected { .. }) => {
            match joiner.phase {
                JoinerPhase::Connecting if joiner.connected || joiner.retrying => {
                    DirectStatus::Redialling { desired_muted }
                }
                JoinerPhase::Connecting => DirectStatus::Connecting { desired_muted },
                JoinerPhase::RetryAt(_) => DirectStatus::Redialling { desired_muted },
                JoinerPhase::Unreachable => DirectStatus::Unreachable { desired_muted },
                JoinerPhase::Rejected => DirectStatus::Rejected { desired_muted },
                JoinerPhase::TimedOut => DirectStatus::TimedOut { desired_muted },
                JoinerPhase::RoomFull => DirectStatus::RoomFull { desired_muted },
            }
        }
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
            }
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
        fn activate_minter(&mut self) -> Result<String, DirectError> {
            let mut state = self.0.lock().unwrap();
            state.activations += 1;
            state.attempt_id += 1;
            let result = state
                .activation_results
                .pop_front()
                .expect("fake activation result");
            if result.is_ok() {
                state.connection = ConnectionState::Waiting;
                state.worker_error = None;
            }
            result
        }

        fn activate_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError> {
            let mut state = self.0.lock().unwrap();
            state.join_activations += 1;
            state.join_targets.push(uri.to_owned());
            state.attempt_id += 1;
            let result = state.join_results.pop_front().expect("fake join result");
            state.connection = if result.is_ok() {
                state.worker_error = None;
                ConnectionState::Waiting
            } else if result == Err(RuntimeJoinError::SecurelyConnected) {
                state.connection
            } else {
                ConnectionState::Idle
            };
            result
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
                    local_seat,
                    peer_seat,
                    peer_address,
                    ..
                } => WorkerStatus::SecurelyConnected {
                    desired_muted: muted,
                    peer_muted,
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
            }
        );
    }

    #[test]
    fn repeated_mint_returns_the_exact_cached_link_after_one_activation() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);

        let first = session.mint().unwrap();
        let repeated = session.mint().unwrap();

        assert_eq!(first, FAKE_URI);
        assert_eq!(repeated, first);
        assert_eq!(fake.activations(), 1);
    }

    #[test]
    fn invalid_join_after_mint_preserves_the_exact_cached_link_and_worker_counts() {
        let (mut session, fake) = fake_session([Ok(FAKE_URI.to_owned())]);
        let minted = session.mint().unwrap();
        let drains = fake.drains();

        assert_eq!(
            session.validate_join("not a capability"),
            Err(SessionJoinError::InvalidCapability)
        );
        assert_eq!(
            session.join("not a capability"),
            Err(SessionJoinError::InvalidCapability)
        );
        assert_eq!(session.mint().unwrap(), minted);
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
        assert_eq!(session.mint().unwrap(), replacement_uri);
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
        let original = session.mint().unwrap();

        session.validate_join(VALID_URI).unwrap();
        assert_eq!(
            session.join(VALID_URI),
            Err(SessionJoinError::SecurelyConnected)
        );

        assert!(matches!(session.role, ApplicationRole::Minter(_)));
        assert_eq!(session.cached_uri.as_deref(), Some(original.as_str()));
        assert_eq!(session.mint().unwrap(), original);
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
        let original = minter.mint().unwrap();
        assert!(matches!(minter.status(), DirectStatus::Listening { .. }));
        assert_eq!(minter_worker.secure_queries(), 0);

        minter_worker.lose_after_unobserved_secure(true);
        assert!(matches!(minter.status(), DirectStatus::Relistening { .. }));
        assert_eq!(minter_worker.secure_queries(), 1);
        assert_eq!(minter.mint().unwrap(), original);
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
        assert_eq!(session.mint().unwrap(), replacement_uri);
        assert_eq!(fake.activations(), 2);
    }

    #[test]
    fn secure_joiner_projects_securely_connected_without_exposing_its_target() {
        let (mut session, fake) = fake_session_with_join([], [Ok(())]);
        session.join(VALID_URI).unwrap();
        fake.set_status(WorkerStatus::SecurelyConnected {
            desired_muted: true,
            peer_muted: false,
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
        assert_eq!(session.mint().unwrap(), FAKE_URI);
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

        let original = session.mint().unwrap();
        let endpoint = Capability::parse(&original).unwrap().endpoints()[0];
        assert_eq!(session.mint().unwrap(), original);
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
        assert_eq!(session.mint().unwrap(), original);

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
            local_addresses: vec![Ipv4Addr::LOCALHOST],
            capture_rate: 48_000,
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout: core.playout,
            reset: core.reset,
            playout_overflows: Arc::new(AtomicU64::new(0)),
        }
    }
}
