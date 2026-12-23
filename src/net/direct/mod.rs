#[allow(dead_code)]
mod bootstrap;
#[allow(dead_code)]
mod capability;
#[allow(dead_code)]
mod control;
mod diagnostic;
#[allow(dead_code)]
mod engine;
mod identity;
#[allow(dead_code)]
mod peer_media;
#[allow(dead_code)]
mod reply;
#[allow(dead_code)]
mod runtime;
#[allow(dead_code)]
mod session;
#[allow(dead_code)]
mod stun;

#[allow(unused_imports)]
pub(crate) use bootstrap::{Error as BootstrapError, RejectReason};
#[allow(unused_imports)]
pub(crate) use capability::{Cleanup, FileError};
#[allow(unused_imports)]
pub(crate) use diagnostic::{
    BootstrapResult, Diagnosed, Diagnostic, EndpointOutcome, IceState, SocketKind, Stamped,
    WorkerExit,
};
#[allow(unused_imports)]
pub(crate) use runtime::{
    Activation, ConnectionState, DEFAULT_STUN_SERVERS, DirectError, DirectHandle, JoinError,
    LocalAddresses, MintedCapability, PreparedMinter, ReplyCode, ReplyError, SessionInput,
    WorkerError, WorkerErrorCategory, WorkerEvent, discover_ipv4_addresses, join, join_file,
    join_file_or_reply, join_loopback, join_loopback_file, mint_loopback, prepare_mint,
    prepare_mint_loopback, read_reply, start_idle,
};
#[allow(unused_imports)]
pub(crate) use session::{
    DirectCounters, DirectSeat, DirectSession, DirectStatus, MintError, Notice, PendingReply,
    ReplyReason, SessionJoinError,
};
#[allow(dead_code)]
mod sdp;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Minter,
    Joiner,
}

impl Role {
    fn local_seat(self) -> u8 {
        match self {
            Self::Minter => 0,
            Self::Joiner => 1,
        }
    }

    fn expected_peer_seat(self) -> u8 {
        match self {
            Self::Minter => 1,
            Self::Joiner => 0,
        }
    }
}
