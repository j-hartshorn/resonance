use std::net::{Ipv4Addr, SocketAddrV4};

use super::bootstrap::{Error as BootstrapError, RejectReason};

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

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Diagnosed<T> {
    pub(crate) value: T,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl<T> From<T> for Diagnosed<T> {
    fn from(value: T) -> Self {
        Self {
            value,
            diagnostics: Vec::new(),
        }
    }
}
