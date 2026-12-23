use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Instant;

use super::bootstrap::{Error as BootstrapError, RejectReason};
use super::runtime::{ReplyError, WorkerError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    Addresses(Vec<Ipv4Addr>),
    BindFailed {
        address: Ipv4Addr,
        socket: SocketKind,
        errno: Option<i32>,
    },
    LinkEndpoints(Vec<SocketAddrV4>),
    JoinStarted(Vec<SocketAddrV4>),
    JoinEndpoint {
        endpoint: SocketAddrV4,
        outcome: EndpointOutcome,
    },
    BootstrapResult(BootstrapResult),
    LocalCandidates {
        attempt: u64,
        addresses: Vec<SocketAddr>,
    },
    RemoteCandidates {
        attempt: u64,
        addresses: Vec<SocketAddr>,
    },
    IceState {
        attempt: u64,
        state: IceState,
    },
    DtlsConnected {
        attempt: u64,
    },
    SecureReady {
        attempt: u64,
        local_seat: u8,
        peer_seat: u8,
        peer: SocketAddr,
    },
    ReceiveError {
        attempt: Option<u64>,
        local: SocketAddr,
        errno: Option<i32>,
        ignored: bool,
    },
    SendFailure {
        attempt: u64,
        local: SocketAddr,
        remote: SocketAddr,
        errno: Option<i32>,
    },
    PublicAddress {
        address: Option<SocketAddrV4>,
        differs_by_server: bool,
    },
    PublicAddressChanged(SocketAddrV4),
    ReplyCreated,
    ReplyAccepted {
        attempt: u64,
    },
    ReplyRefused(ReplyError),
    ReplyFailed {
        attempt: u64,
    },
    ReplyContact {
        attempt: u64,
    },
    Interrupted {
        attempt: u64,
    },
    Resumed {
        attempt: u64,
    },
    AttemptFailed {
        attempt: u64,
        error: WorkerError,
    },
    WorkerExit(WorkerExit),
    LogDropped(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SocketKind {
    Udp,
    Tcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndpointOutcome {
    Refused,
    TimedOut,
    ConnectFailed(Option<i32>),
    Busy,
    Full,
    Failed(BootstrapError),
    FailedAfterReady(BootstrapError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BootstrapResult {
    Answer(SocketAddrV4),
    Rejected(SocketAddrV4, RejectReason),
    Busy,
    Full,
    Unreachable,
    TimedOut,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IceState {
    New,
    Checking,
    Connected,
    Completed,
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerExit {
    Shutdown,
    Error(WorkerError),
    Panic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamped {
    pub(crate) at: Instant,
    pub(crate) diagnostic: Diagnostic,
}

impl Stamped {
    pub(crate) fn now(diagnostic: Diagnostic) -> Self {
        Self {
            at: Instant::now(),
            diagnostic,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Diagnosed<T> {
    pub(crate) value: T,
    pub(crate) diagnostics: Vec<Stamped>,
}

impl<T> From<T> for Diagnosed<T> {
    fn from(value: T) -> Self {
        Self {
            value,
            diagnostics: Vec::new(),
        }
    }
}

#[cfg(test)]
pub(crate) fn unstamped(diagnostics: &[Stamped]) -> Vec<Diagnostic> {
    diagnostics
        .iter()
        .map(|stamped| stamped.diagnostic.clone())
        .collect()
}
