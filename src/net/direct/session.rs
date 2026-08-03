use std::fmt;

use super::capability::Capability;
use super::runtime::{
    ConnectionState, DirectError, DirectHandle, JoinError as RuntimeJoinError, SessionInput,
    WorkerError, start_idle,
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
    SecurelyConnected {
        desired_muted: bool,
        peer_muted: bool,
        local_seat: DirectSeat,
        peer_seat: DirectSeat,
    },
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
    },
}

trait WorkerPort {
    fn activate_minter(&mut self) -> Result<String, DirectError>;
    fn activate_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError>;
    fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError>;
    fn status(&self) -> WorkerStatus;
    fn drain_events(&mut self);
    fn shutdown(self: Box<Self>) -> Result<(), WorkerError>;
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
            (Some(local_seat), Some(peer_seat)) => WorkerStatus::SecurelyConnected {
                desired_muted,
                peer_muted: self.0.peer_muted(),
                local_seat,
                peer_seat,
            },
            _ => WorkerStatus::Disconnected { desired_muted },
        }
    }

    fn drain_events(&mut self) {
        self.0.drain_events();
    }

    fn shutdown(self: Box<Self>) -> Result<(), WorkerError> {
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

enum ApplicationRole {
    Idle,
    Minter,
    Joiner { target: Capability },
}

pub(crate) struct DirectSession {
    worker: Option<Box<dyn WorkerPort>>,
    role: ApplicationRole,
    cached_uri: Option<String>,
}

impl DirectSession {
    pub(crate) fn new(input: SessionInput) -> Result<Self, DirectError> {
        let worker = start_idle(input)?;
        Ok(Self::with_worker(Box::new(RuntimeWorker(worker))))
    }

    fn with_worker(worker: Box<dyn WorkerPort>) -> Self {
        Self {
            worker: Some(worker),
            role: ApplicationRole::Idle,
            cached_uri: None,
        }
    }

    pub(crate) fn mint(&mut self) -> Result<String, MintError> {
        if !self.status().mint_enabled() {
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
                self.cached_uri = Some(uri.clone());
                self.role = ApplicationRole::Minter;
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
        match activation {
            Err(RuntimeJoinError::SecurelyConnected) => {
                self.role = old_role;
                self.cached_uri = old_cached_uri;
                Err(SessionJoinError::SecurelyConnected)
            }
            result => {
                self.role = ApplicationRole::Joiner { target };
                result.map_err(SessionJoinError::Activation)
            }
        }
    }

    fn validate_join_status(&self) -> Result<(), SessionJoinError> {
        let worker = self.worker.as_ref().expect("session worker remains owned");
        if project_status(&self.role, worker.status()).join_enabled() {
            Ok(())
        } else {
            Err(SessionJoinError::SecurelyConnected)
        }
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
        worker.drain_events();
        project_status(&self.role, worker.status())
    }

    pub(crate) fn shutdown(mut self) -> Result<(), WorkerError> {
        self.worker
            .take()
            .expect("session worker remains owned")
            .shutdown()
    }
}

fn project_status(role: &ApplicationRole, worker: WorkerStatus) -> DirectStatus {
    match (role, worker) {
        (
            ApplicationRole::Minter | ApplicationRole::Joiner { .. },
            WorkerStatus::SecurelyConnected {
                desired_muted,
                peer_muted,
                local_seat,
                peer_seat,
            },
        ) => DirectStatus::SecurelyConnected {
            desired_muted,
            peer_muted,
            local_seat,
            peer_seat,
        },
        (ApplicationRole::Minter, WorkerStatus::Disconnected { desired_muted }) => {
            DirectStatus::Listening { desired_muted }
        }
        (
            ApplicationRole::Idle | ApplicationRole::Joiner { .. },
            WorkerStatus::Disconnected { desired_muted },
        )
        | (ApplicationRole::Idle, WorkerStatus::SecurelyConnected { desired_muted, .. }) => {
            DirectStatus::Idle { desired_muted }
        }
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
    use crate::net::direct::runtime::{JoinError, join_loopback};

    use super::*;

    const FAKE_URI: &str = "resonance://join/private-test-capability";
    const VALID_URI: &str =
        "resonance://join/AQJ_AAABG1nAqAEC__8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHw";

    struct FakeState {
        activations: usize,
        activation_results: VecDeque<Result<String, DirectError>>,
        join_activations: usize,
        join_results: VecDeque<Result<(), RuntimeJoinError>>,
        join_targets: Vec<String>,
        worker_status: WorkerStatus,
        drains: usize,
        pushed_samples: Vec<f32>,
        mute_requests: Vec<bool>,
        push_error: Option<WorkerError>,
        mute_error: Option<WorkerError>,
        shutdowns: usize,
        shutdown_result: Result<(), WorkerError>,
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
                drains: 0,
                pushed_samples: Vec::new(),
                mute_requests: Vec::new(),
                push_error: None,
                mute_error: None,
                shutdowns: 0,
                shutdown_result: Ok(()),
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
            self.0.lock().unwrap().worker_status = status;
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

        fn fail_shutdown(&self, error: WorkerError) {
            self.0.lock().unwrap().shutdown_result = Err(error);
        }
    }

    struct FakeWorker(Arc<Mutex<FakeState>>);

    impl WorkerPort for FakeWorker {
        fn activate_minter(&mut self) -> Result<String, DirectError> {
            let mut state = self.0.lock().unwrap();
            state.activations += 1;
            state
                .activation_results
                .pop_front()
                .expect("fake activation result")
        }

        fn activate_joiner(&mut self, uri: &str) -> Result<(), RuntimeJoinError> {
            let mut state = self.0.lock().unwrap();
            state.join_activations += 1;
            state.join_targets.push(uri.to_owned());
            state.join_results.pop_front().expect("fake join result")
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
                    ..
                } => WorkerStatus::SecurelyConnected {
                    desired_muted: muted,
                    peer_muted,
                    local_seat,
                    peer_seat,
                },
            };
            Ok(())
        }

        fn status(&self) -> WorkerStatus {
            self.0.lock().unwrap().worker_status
        }

        fn drain_events(&mut self) {
            self.0.lock().unwrap().drains += 1;
        }

        fn shutdown(self: Box<Self>) -> Result<(), WorkerError> {
            let mut state = self.0.lock().unwrap();
            state.shutdowns += 1;
            state.shutdown_result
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
        let state = Arc::new(Mutex::new(FakeState {
            activation_results: activation_results.into_iter().collect(),
            join_results: join_results.into_iter().collect(),
            ..FakeState::default()
        }));
        (
            DirectSession::with_worker(Box::new(FakeWorker(state.clone()))),
            FakeControl(state),
        )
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
            drains + 1,
            "only the repeated mint polls status"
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
            DirectStatus::Idle {
                desired_muted: false
            }
        );
        assert_eq!(session.mint().unwrap(), replacement_uri);
        assert_eq!(fake.activations(), 2, "the old minter cache was retired");
    }

    #[test]
    fn disconnected_joiner_replacement_delegates_the_exact_second_target() {
        let second = Capability::mint([std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7002)])
            .unwrap()
            .to_uri();
        let (mut session, fake) = fake_session_with_join([], [Ok(()), Ok(())]);

        session.join(VALID_URI).unwrap();
        session.join(&second).unwrap();

        assert_eq!(fake.join_targets(), [VALID_URI, second.as_str()]);
        let ApplicationRole::Joiner { target } = &session.role else {
            panic!("replacement joiner target must remain active")
        };
        assert_eq!(target.to_uri(), second);
        assert_eq!(
            session.status(),
            DirectStatus::Idle {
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

        assert!(matches!(session.role, ApplicationRole::Minter));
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

        let ApplicationRole::Joiner { target } = &session.role else {
            panic!("secure refusal must restore the joiner")
        };
        assert_eq!(target.to_uri(), VALID_URI);
        assert_eq!(session.cached_uri, None);
        assert_eq!(fake.activations(), 1);
        assert_eq!(fake.join_activations(), 1);
    }

    #[test]
    fn failed_valid_join_is_destructive_but_the_joiner_role_is_reusable() {
        let second = Capability::mint([std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7003)])
            .unwrap()
            .to_uri();
        let (mut session, fake) = fake_session_with_join(
            [Ok(FAKE_URI.to_owned())],
            [Err(RuntimeJoinError::Busy), Ok(())],
        );
        session.mint().unwrap();

        assert_eq!(
            session.join(VALID_URI),
            Err(SessionJoinError::Activation(RuntimeJoinError::Busy))
        );
        assert_eq!(
            session.status(),
            DirectStatus::Idle {
                desired_muted: false
            }
        );
        let ApplicationRole::Joiner { target } = &session.role else {
            panic!("failed accepted join must retain its target")
        };
        assert_eq!(target.to_uri(), VALID_URI);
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
        });

        let status = session.status();
        assert_eq!(
            status,
            DirectStatus::SecurelyConnected {
                desired_muted: true,
                peer_muted: false,
                local_seat: DirectSeat::One,
                peer_seat: DirectSeat::Zero,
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
        });
        let connected = session.status();
        let DirectStatus::SecurelyConnected {
            desired_muted,
            peer_muted,
            local_seat,
            peer_seat,
        } = connected
        else {
            panic!("connected status expected")
        };

        assert!(desired_muted);
        assert!(peer_muted);
        assert_eq!((local_seat.as_u8(), peer_seat.as_u8()), (0, 1));
        assert_eq!(fake.drains(), drains + 4);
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
        };
        fake.fail_shutdown(worker_error);

        assert_eq!(session.shutdown(), Err(worker_error));
        assert_eq!(fake.shutdowns(), 1);
    }

    #[test]
    fn real_loopback_minter_reuses_one_listener_across_connection_and_peer_loss() {
        let mut session = DirectSession::new(session_input()).unwrap();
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
        assert_eq!(
            session.status(),
            DirectStatus::SecurelyConnected {
                desired_muted: false,
                peer_muted: false,
                local_seat: DirectSeat::Zero,
                peer_seat: DirectSeat::One,
            }
        );
        assert!(!session.status().mint_enabled());
        assert_eq!(session.mint(), Err(MintError::SecurelyConnected));

        joiner.shutdown().unwrap();
        wait_for(|| {
            session.status()
                == DirectStatus::Listening {
                    desired_muted: false,
                }
        });
        assert_eq!(session.mint().unwrap(), original);

        session.shutdown().unwrap();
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
