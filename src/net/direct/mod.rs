#[allow(dead_code)]
mod bootstrap;
#[allow(dead_code)]
mod capability;
#[allow(dead_code)]
mod control;
#[allow(dead_code)]
mod engine;
#[allow(dead_code)]
mod runtime;

#[allow(unused_imports)]
pub(crate) use bootstrap::RejectReason;
#[allow(unused_imports)]
pub(crate) use capability::{Cleanup, FileError};
#[allow(unused_imports)]
pub(crate) use runtime::{
    ConnectionState, DirectError, DirectHandle, JoinError, MintedCapability, SessionInput,
    WorkerError, WorkerErrorCategory, WorkerEvent, join_loopback, mint_loopback,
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
