use super::capability::Capability;
use super::diagnostic::{BootstrapResult, Diagnosed, Diagnostic, EndpointOutcome, Stamped};
use futures::{StreamExt as _, stream::FuturesUnordered};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

const MAGIC: &[u8; 4] = b"RSB1";
const MAC_DOMAIN: &[u8] = b"resonance/bootstrap/v1\0";
const INNER_HEADER_LEN: usize = 89;
const TAG_LEN: usize = 32;
const MIN_FRAME_LEN: usize = INNER_HEADER_LEN + TAG_LEN;
const MAX_PAYLOAD_LEN: usize = 32_768;
const MAX_FRAME_LEN: usize = INNER_HEADER_LEN + MAX_PAYLOAD_LEN + TAG_LEN;
const ZERO: [u8; 32] = [0; 32];
const MAX_OPEN_CONNECTIONS: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub(super) const RESERVATION_TIMEOUT: Duration = Duration::from_secs(10);

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    JoinerToMinter,
    MinterToJoiner,
}

impl fmt::Display for Direction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::JoinerToMinter => formatter.write_str("joiner to minter"),
            Self::MinterToJoiner => formatter.write_str("minter to joiner"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageType {
    Hello = 0x01,
    Ready = 0x02,
    Offer = 0x03,
    Answer = 0x04,
    Busy = 0x05,
    Full = 0x06,
    Reject = 0x07,
}

impl MessageType {
    fn from_byte(value: u8) -> Result<Self, Error> {
        match value {
            0x01 => Ok(Self::Hello),
            0x02 => Ok(Self::Ready),
            0x03 => Ok(Self::Offer),
            0x04 => Ok(Self::Answer),
            0x05 => Ok(Self::Busy),
            0x06 => Ok(Self::Full),
            0x07 => Ok(Self::Reject),
            _ => Err(Error::Malformed),
        }
    }

    fn direction(self) -> Direction {
        match self {
            Self::Hello | Self::Offer => Direction::JoinerToMinter,
            Self::Ready | Self::Answer | Self::Busy | Self::Full | Self::Reject => {
                Direction::MinterToJoiner
            }
        }
    }
}

impl fmt::Display for MessageType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Hello => "hello",
            Self::Ready => "ready",
            Self::Offer => "offer",
            Self::Answer => "answer",
            Self::Busy => "busy",
            Self::Full => "full",
            Self::Reject => "reject",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RejectReason {
    MalformedSdp = 1,
    UnsupportedSdp = 2,
    LocalSetup = 3,
}

impl RejectReason {
    fn from_byte(value: u8) -> Result<Self, Error> {
        match value {
            1 => Ok(Self::MalformedSdp),
            2 => Ok(Self::UnsupportedSdp),
            3 => Ok(Self::LocalSetup),
            _ => Err(Error::Malformed),
        }
    }
}

impl fmt::Display for RejectReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MalformedSdp => "malformed SDP",
            Self::UnsupportedSdp => "unsupported SDP shape",
            Self::LocalSetup => "local setup failure",
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Frame {
    message_type: MessageType,
    nonce: [u8; 32],
    challenge: [u8; 32],
    payload: Vec<u8>,
}

impl Frame {
    fn hello(nonce: [u8; 32]) -> Self {
        Self::new(MessageType::Hello, nonce, ZERO, Vec::new())
    }

    fn ready(nonce: [u8; 32], challenge: [u8; 32]) -> Self {
        Self::new(MessageType::Ready, nonce, challenge, Vec::new())
    }

    fn offer(nonce: [u8; 32], challenge: [u8; 32], sdp: &[u8]) -> Self {
        Self::new(MessageType::Offer, nonce, challenge, sdp.to_vec())
    }

    fn answer(nonce: [u8; 32], challenge: [u8; 32], sdp: &[u8]) -> Self {
        Self::new(MessageType::Answer, nonce, challenge, sdp.to_vec())
    }

    fn busy(nonce: [u8; 32]) -> Self {
        Self::new(MessageType::Busy, nonce, ZERO, Vec::new())
    }

    fn full(nonce: [u8; 32]) -> Self {
        Self::new(MessageType::Full, nonce, ZERO, Vec::new())
    }

    fn reject(nonce: [u8; 32], challenge: [u8; 32], reason: RejectReason) -> Self {
        Self::new(MessageType::Reject, nonce, challenge, vec![reason as u8])
    }

    fn new(
        message_type: MessageType,
        nonce: [u8; 32],
        challenge: [u8; 32],
        payload: Vec<u8>,
    ) -> Self {
        Self {
            message_type,
            nonce,
            challenge,
            payload,
        }
    }

    fn validate_shape(&self) -> Result<(), Error> {
        if self.nonce == ZERO || self.payload.len() > MAX_PAYLOAD_LEN {
            return Err(Error::Malformed);
        }
        let valid = match self.message_type {
            MessageType::Hello => self.challenge == ZERO && self.payload.is_empty(),
            MessageType::Ready => self.challenge != ZERO && self.payload.is_empty(),
            MessageType::Offer | MessageType::Answer => {
                self.challenge != ZERO && !self.payload.is_empty()
            }
            MessageType::Busy | MessageType::Full => {
                self.challenge == ZERO && self.payload.is_empty()
            }
            MessageType::Reject => {
                self.challenge != ZERO
                    && self.payload.len() == 1
                    && RejectReason::from_byte(self.payload[0]).is_ok()
            }
        };
        if valid { Ok(()) } else { Err(Error::Malformed) }
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Frame")
            .field("message_type", &self.message_type)
            .field("nonce", &"<redacted>")
            .field("challenge", &"<redacted>")
            .field("payload", &"<redacted>")
            .finish()
    }
}

impl fmt::Display for Frame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} bootstrap frame (<redacted>)",
            self.message_type
        )
    }
}

fn encode(frame: &Frame, capability: &Capability) -> Result<Vec<u8>, Error> {
    frame.validate_shape()?;
    let frame_len = INNER_HEADER_LEN + frame.payload.len() + TAG_LEN;
    let mut encoded = Vec::with_capacity(4 + frame_len);
    encoded.extend_from_slice(&(frame_len as u32).to_be_bytes());
    encoded.extend_from_slice(MAGIC);
    encoded.push(frame.message_type as u8);
    encoded.extend_from_slice(capability.context().as_bytes());
    encoded.extend_from_slice(&frame.nonce);
    encoded.extend_from_slice(&frame.challenge);
    encoded.extend_from_slice(&(frame.payload.len() as u32).to_be_bytes());
    encoded.extend_from_slice(&frame.payload);
    let tag = sign(
        &encoded[4..],
        key_for_direction(capability, frame.message_type.direction()),
    );
    encoded.extend_from_slice(&tag);
    Ok(encoded)
}

fn decode(
    encoded: &[u8],
    capability: &Capability,
    expected_direction: Direction,
) -> Result<Frame, Error> {
    if encoded.len() < 4 {
        return Err(Error::Malformed);
    }
    let frame_len = u32::from_be_bytes(encoded[..4].try_into().unwrap()) as usize;
    if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&frame_len) || encoded.len() != 4 + frame_len {
        return Err(Error::Malformed);
    }
    if &encoded[4..8] != MAGIC {
        return Err(Error::Malformed);
    }
    let message_type = MessageType::from_byte(encoded[8])?;
    if message_type.direction() != expected_direction {
        return Err(Error::Malformed);
    }
    let payload_len = u32::from_be_bytes(encoded[89..93].try_into().unwrap()) as usize;
    if payload_len > MAX_PAYLOAD_LEN || frame_len != INNER_HEADER_LEN + payload_len + TAG_LEN {
        return Err(Error::Malformed);
    }
    let tag_start = 4 + INNER_HEADER_LEN + payload_len;
    let mut mac = mac(key_for_direction(capability, message_type.direction()));
    mac.update(MAC_DOMAIN);
    mac.update(&encoded[4..tag_start]);
    mac.verify_slice(&encoded[tag_start..])
        .map_err(|_| Error::Authentication)?;
    if &encoded[9..25] != capability.context().as_bytes() {
        return Err(Error::Authentication);
    }

    let frame = Frame::new(
        message_type,
        encoded[25..57].try_into().unwrap(),
        encoded[57..89].try_into().unwrap(),
        encoded[93..tag_start].to_vec(),
    );
    frame.validate_shape()?;
    Ok(frame)
}

fn key_for_direction(capability: &Capability, direction: Direction) -> [u8; 32] {
    match direction {
        Direction::JoinerToMinter => *capability.joiner_to_minter_key().as_bytes(),
        Direction::MinterToJoiner => *capability.minter_to_joiner_key().as_bytes(),
    }
}

fn mac(key: [u8; 32]) -> HmacSha256 {
    HmacSha256::new_from_slice(&key).expect("HMAC accepts a 32-byte key")
}

fn sign(input: &[u8], key: [u8; 32]) -> [u8; TAG_LEN] {
    let mut mac = mac(key);
    mac.update(MAC_DOMAIN);
    mac.update(input);
    mac.finalize().into_bytes().into()
}

#[derive(Clone, Copy)]
struct Settings {
    max_open_connections: usize,
    connect_timeout: Duration,
    io_timeout: Duration,
    reservation_timeout: Duration,
}

impl Settings {
    fn production() -> Self {
        Self {
            max_open_connections: MAX_OPEN_CONNECTIONS,
            connect_timeout: CONNECT_TIMEOUT,
            io_timeout: IO_TIMEOUT,
            reservation_timeout: RESERVATION_TIMEOUT,
        }
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BootstrapSettings")
    }
}

impl fmt::Display for Settings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bootstrap settings")
    }
}

#[derive(Clone)]
pub(super) struct Admission {
    inner: Arc<Mutex<AdmissionInner>>,
}

struct AdmissionInner {
    state: AdmissionState,
    next_generation: u64,
}

enum AdmissionState {
    Vacant,
    Reserved {
        generation: u64,
        deadline: Option<Instant>,
    },
    Occupied {
        generation: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdmissionStatus {
    Vacant,
    Reserved,
    Occupied,
}

impl fmt::Display for AdmissionStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Vacant => "vacant",
            Self::Reserved => "reserved",
            Self::Occupied => "occupied",
        })
    }
}

impl Admission {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(AdmissionInner {
                state: AdmissionState::Vacant,
                next_generation: 1,
            })),
        }
    }

    fn admit(&self, now: Instant) -> AdmissionDecision {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.expire(now);
        match inner.state {
            AdmissionState::Vacant => {
                let generation = inner.next_generation;
                inner.next_generation = inner.next_generation.wrapping_add(1);
                inner.state = AdmissionState::Reserved {
                    generation,
                    deadline: None,
                };
                AdmissionDecision::Ready(Reservation {
                    admission: self.clone(),
                    generation,
                    lease: None,
                    active: true,
                })
            }
            AdmissionState::Reserved { .. } => AdmissionDecision::Busy,
            AdmissionState::Occupied { .. } => AdmissionDecision::Full,
        }
    }

    pub(super) fn reserve(&self, now: Instant, timeout: Duration) -> Result<Reservation, Refusal> {
        match self.admit(now) {
            AdmissionDecision::Ready(mut reservation) => {
                reservation
                    .arm(now, timeout)
                    .expect("a new reservation is unarmed");
                Ok(reservation)
            }
            AdmissionDecision::Busy => Err(Refusal::Busy),
            AdmissionDecision::Full => Err(Refusal::Full),
        }
    }

    fn status(&self, now: Instant) -> AdmissionStatus {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.expire(now);
        match inner.state {
            AdmissionState::Vacant => AdmissionStatus::Vacant,
            AdmissionState::Reserved { .. } => AdmissionStatus::Reserved,
            AdmissionState::Occupied { .. } => AdmissionStatus::Occupied,
        }
    }
}

impl Default for Admission {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Admission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Admission")
    }
}

impl fmt::Display for Admission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bootstrap admission")
    }
}

impl AdmissionInner {
    fn expire(&mut self, now: Instant) {
        if matches!(
            self.state,
            AdmissionState::Reserved {
                deadline: Some(deadline),
                ..
            } if now >= deadline
        ) {
            self.state = AdmissionState::Vacant;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    Busy,
    Full,
}

enum AdmissionDecision {
    Ready(Reservation),
    Busy,
    Full,
}

impl fmt::Debug for AdmissionDecision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ready(_) => "Ready(<redacted reservation>)",
            Self::Busy => "Busy",
            Self::Full => "Full",
        })
    }
}

impl fmt::Display for AdmissionDecision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ready(_) => "ready",
            Self::Busy => "busy",
            Self::Full => "full",
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ReservationLease {
    generation: u64,
    deadline: Instant,
}

impl ReservationLease {
    pub(super) fn deadline(self) -> Instant {
        self.deadline
    }
}

impl fmt::Debug for ReservationLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ReservationLease(<redacted>)")
    }
}

impl fmt::Display for ReservationLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bootstrap reservation lease")
    }
}

pub(super) struct Reservation {
    admission: Admission,
    generation: u64,
    lease: Option<ReservationLease>,
    active: bool,
}

impl Reservation {
    fn arm(
        &mut self,
        now: Instant,
        reservation_timeout: Duration,
    ) -> Result<ReservationLease, Error> {
        let mut inner = self
            .admission
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        inner.expire(now);
        if !matches!(
            inner.state,
            AdmissionState::Reserved {
                generation,
                deadline: None,
            } if generation == self.generation
        ) {
            return Err(Error::ReservationExpired);
        }

        let lease = ReservationLease {
            generation: self.generation,
            deadline: now + reservation_timeout,
        };
        inner.state = AdmissionState::Reserved {
            generation: lease.generation,
            deadline: Some(lease.deadline),
        };
        self.lease = Some(lease);
        Ok(lease)
    }

    pub(super) fn lease(&self) -> ReservationLease {
        self.lease.expect("armed reservation")
    }

    fn ensure_current(&self, now: Instant) -> Result<(), Error> {
        if self.is_current(now) {
            Ok(())
        } else {
            Err(Error::ReservationExpired)
        }
    }

    fn is_current(&self, now: Instant) -> bool {
        let Some(lease) = self.lease else {
            return false;
        };
        let mut inner = self
            .admission
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        inner.expire(now);
        matches!(
            inner.state,
            AdmissionState::Reserved {
                generation,
                deadline: Some(deadline),
            } if generation == lease.generation && deadline == lease.deadline && now < deadline
        )
    }

    pub(super) fn replacing(
        occupancy: &Occupancy,
        now: Instant,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let admission = occupancy.admission.clone();
        let mut inner = admission
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !matches!(
            inner.state,
            AdmissionState::Occupied { generation } if generation == occupancy.generation
        ) {
            return Err(Error::ReservationExpired);
        }
        let lease = ReservationLease {
            generation: inner.next_generation,
            deadline: now + timeout,
        };
        inner.next_generation = inner.next_generation.wrapping_add(1);
        inner.state = AdmissionState::Reserved {
            generation: lease.generation,
            deadline: Some(lease.deadline),
        };
        drop(inner);
        Ok(Self {
            admission,
            generation: lease.generation,
            lease: Some(lease),
            active: true,
        })
    }

    pub(super) fn commit(mut self, now: Instant) -> Result<Occupancy, Error> {
        let Some(lease) = self.lease else {
            return Err(Error::ReservationExpired);
        };
        let admission = self.admission.clone();
        let mut inner = admission
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        inner.expire(now);
        if now < lease.deadline
            && matches!(
                inner.state,
                AdmissionState::Reserved {
                    generation,
                    deadline: Some(deadline),
                } if generation == lease.generation && deadline == lease.deadline
            )
        {
            inner.state = AdmissionState::Occupied {
                generation: lease.generation,
            };
            drop(inner);
            self.active = false;
            Ok(Occupancy {
                admission,
                generation: lease.generation,
            })
        } else {
            Err(Error::ReservationExpired)
        }
    }
}

#[cfg(test)]
pub(super) fn test_reservation(
    admission: &Admission,
    now: Instant,
    timeout: Duration,
) -> Reservation {
    let AdmissionDecision::Ready(mut reservation) = admission.admit(now) else {
        panic!("vacant test admission expected")
    };
    reservation.arm(now, timeout).unwrap();
    reservation
}

impl fmt::Debug for Reservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Reservation(<redacted>)")
    }
}

impl fmt::Display for Reservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("provisional reservation")
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut inner = self
            .admission
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if matches!(
            inner.state,
            AdmissionState::Reserved { generation, .. } if generation == self.generation
        ) {
            inner.state = AdmissionState::Vacant;
        }
    }
}

pub(super) struct Occupancy {
    admission: Admission,
    generation: u64,
}

impl fmt::Debug for Occupancy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Occupancy(<redacted>)")
    }
}

impl fmt::Display for Occupancy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("occupied bootstrap seat")
    }
}

impl Drop for Occupancy {
    fn drop(&mut self) {
        let mut inner = self
            .admission
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if matches!(
            inner.state,
            AdmissionState::Occupied { generation } if generation == self.generation
        ) {
            inner.state = AdmissionState::Vacant;
        }
    }
}

#[derive(Clone)]
pub(super) struct Minter {
    capability: Capability,
    admission: Admission,
    settings: Settings,
}

impl Minter {
    pub(super) fn new(capability: Capability, admission: Admission) -> Self {
        Self {
            capability,
            admission,
            settings: Settings::production(),
        }
    }

    async fn handle<S, H, F>(&self, mut stream: S, handler: H) -> Result<MinterOutcome, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin,
        H: FnOnce(String, ReservationLease) -> F,
        F: Future<Output = Result<String, RejectReason>>,
    {
        let hello = self.read(&mut stream, Direction::JoinerToMinter).await?;
        if hello.message_type != MessageType::Hello {
            return Err(Error::Protocol);
        }

        let mut reservation = match self.admission.admit(Instant::now()) {
            AdmissionDecision::Ready(reservation) => reservation,
            AdmissionDecision::Busy => {
                self.write(&mut stream, &Frame::busy(hello.nonce)).await?;
                return Ok(MinterOutcome::Busy);
            }
            AdmissionDecision::Full => {
                self.write(&mut stream, &Frame::full(hello.nonce)).await?;
                return Ok(MinterOutcome::Full);
            }
        };

        let challenge = fresh_nonzero()?;
        self.write(&mut stream, &Frame::ready(hello.nonce, challenge))
            .await?;
        let lease = reservation.arm(Instant::now(), self.settings.reservation_timeout)?;
        let offer = self
            .read_before(&mut stream, Direction::JoinerToMinter, lease.deadline())
            .await?;
        reservation.ensure_current(Instant::now())?;
        if offer.message_type != MessageType::Offer
            || offer.nonce != hello.nonce
            || offer.challenge != challenge
        {
            return Err(Error::Protocol);
        }
        let offer = match String::from_utf8(offer.payload) {
            Ok(offer) => offer,
            Err(_) => {
                self.write_for_reservation(
                    &mut stream,
                    &Frame::reject(hello.nonce, challenge, RejectReason::MalformedSdp),
                    &reservation,
                    lease,
                )
                .await?;
                return Ok(MinterOutcome::Rejected(RejectReason::MalformedSdp));
            }
        };

        let handler_result = tokio::time::timeout_at(
            tokio::time::Instant::from_std(lease.deadline()),
            handler(offer, lease),
        )
        .await
        .map_err(|_| Error::Timeout)?;
        reservation.ensure_current(Instant::now())?;
        match handler_result {
            Ok(answer) if !answer.is_empty() => {
                self.write_for_reservation(
                    &mut stream,
                    &Frame::answer(hello.nonce, challenge, answer.as_bytes()),
                    &reservation,
                    lease,
                )
                .await?;
                Ok(MinterOutcome::Answered(reservation))
            }
            Ok(_) => {
                self.write_for_reservation(
                    &mut stream,
                    &Frame::reject(hello.nonce, challenge, RejectReason::LocalSetup),
                    &reservation,
                    lease,
                )
                .await?;
                Ok(MinterOutcome::Rejected(RejectReason::LocalSetup))
            }
            Err(reason) => {
                self.write_for_reservation(
                    &mut stream,
                    &Frame::reject(hello.nonce, challenge, reason),
                    &reservation,
                    lease,
                )
                .await?;
                Ok(MinterOutcome::Rejected(reason))
            }
        }
    }

    async fn read<S: AsyncRead + Unpin>(
        &self,
        stream: &mut S,
        direction: Direction,
    ) -> Result<Frame, Error> {
        let encoded = read_encoded_frame(stream, self.settings.io_timeout).await?;
        decode(&encoded, &self.capability, direction)
    }

    async fn read_before<S: AsyncRead + Unpin>(
        &self,
        stream: &mut S,
        direction: Direction,
        deadline: Instant,
    ) -> Result<Frame, Error> {
        tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            self.read(stream, direction),
        )
        .await
        .map_err(|_| Error::Timeout)?
    }

    async fn write<S: AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        frame: &Frame,
    ) -> Result<(), Error> {
        let encoded = encode(frame, &self.capability)?;
        write_encoded_frame(stream, &encoded, self.settings.io_timeout).await
    }

    async fn write_for_reservation<S: AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        frame: &Frame,
        reservation: &Reservation,
        lease: ReservationLease,
    ) -> Result<(), Error> {
        reservation.ensure_current(Instant::now())?;
        tokio::time::timeout_at(
            tokio::time::Instant::from_std(lease.deadline()),
            self.write(stream, frame),
        )
        .await
        .map_err(|_| Error::Timeout)??;
        reservation.ensure_current(Instant::now())
    }
}

impl fmt::Debug for Minter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Minter(<redacted capability>)")
    }
}

impl fmt::Display for Minter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("authenticated bootstrap minter")
    }
}

pub(super) enum MinterOutcome {
    Answered(Reservation),
    Busy,
    Full,
    Rejected(RejectReason),
}

impl fmt::Debug for MinterOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Answered(_) => "Answered(<redacted reservation>)",
            Self::Busy => "Busy",
            Self::Full => "Full",
            Self::Rejected(_) => "Rejected(<redacted>)",
        })
    }
}

impl fmt::Display for MinterOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Answered(_) => "bootstrap answered",
            Self::Busy => "bootstrap busy",
            Self::Full => "bootstrap full",
            Self::Rejected(_) => "bootstrap rejected",
        })
    }
}

#[derive(Clone)]
pub(super) struct Joiner {
    capability: Capability,
    settings: Settings,
}

impl Joiner {
    pub(super) fn capability(&self) -> &Capability {
        &self.capability
    }

    pub(super) fn new(capability: Capability) -> Self {
        Self {
            capability,
            settings: Settings::production(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_reservation_timeout(
        capability: Capability,
        reservation_timeout: Duration,
    ) -> Self {
        let mut settings = Settings::production();
        settings.reservation_timeout = reservation_timeout;
        Self {
            capability,
            settings,
        }
    }

    pub(super) async fn offer(&self, offer: String) -> Diagnosed<Result<JoinOutcome, Error>> {
        let mut diagnostics = Vec::new();
        let (value, result) = 'race: {
            let mut attempts = match self.attempts(offer) {
                Ok(attempts) => attempts,
                Err(error) => break 'race (Err(error), failed_result(error)),
            };
            let mut busy = false;
            let mut full = false;
            let mut failure = Error::Connect;
            let mut ready_failure = None;
            while let Some((endpoint, attempt)) = attempts.next().await {
                let outcome = match attempt {
                    Attempt::Unconnected(outcome, error) => {
                        failure = preferred_error(failure, error);
                        outcome
                    }
                    Attempt::Conversed(_, Ok(JoinOutcome::Answer(answer))) => {
                        break 'race (
                            Ok(JoinOutcome::Answer(answer)),
                            BootstrapResult::Answer(endpoint),
                        );
                    }
                    Attempt::Conversed(_, Ok(JoinOutcome::Rejected(reason))) => {
                        break 'race (
                            Ok(JoinOutcome::Rejected(reason)),
                            BootstrapResult::Rejected(endpoint, reason),
                        );
                    }
                    Attempt::Conversed(_, Ok(JoinOutcome::Busy)) => {
                        busy = true;
                        EndpointOutcome::Busy
                    }
                    Attempt::Conversed(_, Ok(JoinOutcome::Full)) => {
                        full = true;
                        EndpointOutcome::Full
                    }
                    Attempt::Conversed(true, Err(error)) => {
                        ready_failure = Some(
                            ready_failure.map_or(error, |current| preferred_error(current, error)),
                        );
                        EndpointOutcome::FailedAfterReady(error)
                    }
                    Attempt::Conversed(false, Err(error)) => {
                        failure = preferred_error(failure, error);
                        EndpointOutcome::Failed(error)
                    }
                };
                diagnostics.push(Stamped::now(Diagnostic::JoinEndpoint { endpoint, outcome }));
            }
            if let Some(error) = ready_failure {
                (Err(error), failed_result(error))
            } else if full {
                (Ok(JoinOutcome::Full), BootstrapResult::Full)
            } else if busy {
                (Ok(JoinOutcome::Busy), BootstrapResult::Busy)
            } else {
                (Err(failure), failed_result(failure))
            }
        };
        // Endpoints without a join_endpoint line were cancelled when the winner answered.
        diagnostics.push(Stamped::now(Diagnostic::BootstrapResult(result)));
        Diagnosed { value, diagnostics }
    }

    fn attempts(
        &self,
        offer: String,
    ) -> Result<FuturesUnordered<impl Future<Output = (SocketAddrV4, Attempt)>>, Error> {
        if offer.is_empty() || offer.len() > MAX_PAYLOAD_LEN {
            return Err(Error::Malformed);
        }
        let connect_deadline = tokio::time::Instant::now() + self.settings.connect_timeout;
        let attempts = FuturesUnordered::new();
        for &endpoint in self.capability.endpoints() {
            let joiner = self.clone();
            let offer = offer.clone();
            let nonce = fresh_nonzero()?;
            attempts.push(async move {
                let mut stream =
                    match tokio::time::timeout_at(connect_deadline, TcpStream::connect(endpoint))
                        .await
                    {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                            let refused =
                                Attempt::Unconnected(EndpointOutcome::Refused, Error::Connect);
                            return (endpoint, refused);
                        }
                        Ok(Err(error)) => {
                            let outcome = EndpointOutcome::ConnectFailed(error.raw_os_error());
                            return (endpoint, Attempt::Unconnected(outcome, Error::Connect));
                        }
                        Err(_) => {
                            let timed_out =
                                Attempt::Unconnected(EndpointOutcome::TimedOut, Error::Timeout);
                            return (endpoint, timed_out);
                        }
                    };
                let (reached_ready, result) = joiner.converse(&mut stream, &offer, nonce).await;
                (endpoint, Attempt::Conversed(reached_ready, result))
            });
        }
        Ok(attempts)
    }

    async fn converse<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        offer: &str,
        nonce: [u8; 32],
    ) -> (bool, Result<JoinOutcome, Error>) {
        let status = match async {
            self.write(stream, &Frame::hello(nonce)).await?;
            let status = self.read(stream, Direction::MinterToJoiner).await?;
            if status.nonce != nonce {
                return Err(Error::Protocol);
            }
            Ok(status)
        }
        .await
        {
            Ok(status) => status,
            Err(error) => return (false, Err(error)),
        };
        match status.message_type {
            MessageType::Busy => (false, Ok(JoinOutcome::Busy)),
            MessageType::Full => (false, Ok(JoinOutcome::Full)),
            MessageType::Ready => {
                let readiness_deadline = Instant::now() + self.settings.reservation_timeout;
                let challenge = status.challenge;
                let result = async {
                    self.write_before(
                        stream,
                        &Frame::offer(nonce, challenge, offer.as_bytes()),
                        readiness_deadline,
                    )
                    .await?;
                    let response = self
                        .read_before(stream, Direction::MinterToJoiner, readiness_deadline)
                        .await?;
                    if response.nonce != nonce || response.challenge != challenge {
                        return Err(Error::Protocol);
                    }
                    match response.message_type {
                        MessageType::Answer => String::from_utf8(response.payload)
                            .map(|sdp| {
                                JoinOutcome::Answer(AuthenticatedAnswer {
                                    sdp,
                                    readiness_deadline,
                                })
                            })
                            .map_err(|_| Error::Malformed),
                        MessageType::Reject => Ok(JoinOutcome::Rejected(RejectReason::from_byte(
                            response.payload[0],
                        )?)),
                        _ => Err(Error::Protocol),
                    }
                }
                .await;
                (true, result)
            }
            _ => (false, Err(Error::Protocol)),
        }
    }

    async fn read<S: AsyncRead + Unpin>(
        &self,
        stream: &mut S,
        direction: Direction,
    ) -> Result<Frame, Error> {
        let encoded = read_encoded_frame(stream, self.settings.io_timeout).await?;
        decode(&encoded, &self.capability, direction)
    }

    async fn read_before<S: AsyncRead + Unpin>(
        &self,
        stream: &mut S,
        direction: Direction,
        deadline: Instant,
    ) -> Result<Frame, Error> {
        tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            self.read(stream, direction),
        )
        .await
        .map_err(|_| Error::Timeout)?
    }

    async fn write<S: AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        frame: &Frame,
    ) -> Result<(), Error> {
        let encoded = encode(frame, &self.capability)?;
        write_encoded_frame(stream, &encoded, self.settings.io_timeout).await
    }

    async fn write_before<S: AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        frame: &Frame,
        deadline: Instant,
    ) -> Result<(), Error> {
        tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            self.write(stream, frame),
        )
        .await
        .map_err(|_| Error::Timeout)?
    }
}

impl fmt::Debug for Joiner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Joiner(<redacted capability>)")
    }
}

impl fmt::Display for Joiner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("authenticated bootstrap joiner")
    }
}

pub(super) struct AuthenticatedAnswer {
    sdp: String,
    readiness_deadline: Instant,
}

impl AuthenticatedAnswer {
    pub(super) fn into_parts(self) -> (String, Instant) {
        (self.sdp, self.readiness_deadline)
    }
}

pub(super) enum JoinOutcome {
    Answer(AuthenticatedAnswer),
    Busy,
    Full,
    Rejected(RejectReason),
}

impl JoinOutcome {
    pub(super) fn into_answer(self) -> Option<String> {
        match self {
            Self::Answer(answer) => Some(answer.sdp),
            _ => None,
        }
    }
}

impl fmt::Debug for JoinOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Answer(_) => "Answer(<redacted SDP>)",
            Self::Busy => "Busy",
            Self::Full => "Full",
            Self::Rejected(_) => "Rejected(<redacted>)",
        })
    }
}

impl fmt::Display for JoinOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Answer(_) => "bootstrap answered",
            Self::Busy => "bootstrap busy",
            Self::Full => "bootstrap full",
            Self::Rejected(_) => "bootstrap rejected",
        })
    }
}

#[derive(Clone)]
pub(super) struct ConnectionLimit {
    permits: Arc<Semaphore>,
}

impl ConnectionLimit {
    pub(super) fn new() -> Self {
        Self::with_max(MAX_OPEN_CONNECTIONS)
    }

    fn with_max(max_open_connections: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_open_connections)),
        }
    }

    fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.permits).try_acquire_owned().ok()
    }
}

pub(super) struct BootstrapServer {
    listener: TcpListener,
    minter: Minter,
    connection_limit: ConnectionLimit,
}

impl BootstrapServer {
    pub(super) fn new(listener: TcpListener, capability: Capability, admission: Admission) -> Self {
        Self::with_connection_limit(listener, capability, admission, ConnectionLimit::new())
    }

    pub(super) fn with_connection_limit(
        listener: TcpListener,
        capability: Capability,
        admission: Admission,
        connection_limit: ConnectionLimit,
    ) -> Self {
        Self::build(
            listener,
            capability,
            admission,
            Settings::production(),
            connection_limit,
        )
    }

    fn with_settings(
        listener: TcpListener,
        capability: Capability,
        admission: Admission,
        settings: Settings,
    ) -> Self {
        let connection_limit = ConnectionLimit::with_max(settings.max_open_connections);
        Self::build(listener, capability, admission, settings, connection_limit)
    }

    fn build(
        listener: TcpListener,
        capability: Capability,
        admission: Admission,
        settings: Settings,
        connection_limit: ConnectionLimit,
    ) -> Self {
        Self {
            listener,
            minter: Minter {
                capability,
                admission,
                settings,
            },
            connection_limit,
        }
    }

    pub(super) fn local_addr(&self) -> Result<SocketAddr, Error> {
        self.listener.local_addr().map_err(Error::from)
    }

    pub(super) async fn accept(&self) -> Result<Accepted, Error> {
        let (stream, _) = self.listener.accept().await.map_err(Error::from)?;
        match self.connection_limit.try_acquire() {
            Some(permit) => Ok(Accepted::Connection(Box::new(AcceptedConnection {
                stream,
                minter: self.minter.clone(),
                _permit: permit,
            }))),
            None => {
                drop(stream);
                Ok(Accepted::Capacity)
            }
        }
    }
}

impl fmt::Debug for BootstrapServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BootstrapServer(<redacted>)")
    }
}

impl fmt::Display for BootstrapServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bounded bootstrap server")
    }
}

pub(super) enum Accepted {
    Connection(Box<AcceptedConnection>),
    Capacity,
}

impl fmt::Debug for Accepted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Connection(_) => "Connection(<redacted>)",
            Self::Capacity => "Capacity",
        })
    }
}

impl fmt::Display for Accepted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Connection(_) => "accepted bootstrap connection",
            Self::Capacity => "bootstrap connection capacity reached",
        })
    }
}

pub(super) struct AcceptedConnection {
    stream: TcpStream,
    minter: Minter,
    _permit: OwnedSemaphorePermit,
}

impl AcceptedConnection {
    pub(super) async fn handle<H, F>(self, handler: H) -> Result<MinterOutcome, Error>
    where
        H: FnOnce(String, ReservationLease) -> F,
        F: Future<Output = Result<String, RejectReason>>,
    {
        let Self {
            stream,
            minter,
            _permit: permit,
        } = self;
        let outcome = minter.handle(stream, handler).await;
        drop(permit);
        outcome
    }
}

impl fmt::Debug for AcceptedConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AcceptedConnection(<redacted>)")
    }
}

impl fmt::Display for AcceptedConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("accepted bootstrap connection")
    }
}

enum Attempt {
    Unconnected(EndpointOutcome, Error),
    Conversed(bool, Result<JoinOutcome, Error>),
}

fn failed_result(error: Error) -> BootstrapResult {
    match error {
        Error::Connect => BootstrapResult::Unreachable,
        Error::Timeout => BootstrapResult::TimedOut,
        _ => BootstrapResult::Failed,
    }
}

fn preferred_error(current: Error, candidate: Error) -> Error {
    let priority = |error| match error {
        Error::Authentication => 5,
        Error::Protocol | Error::Malformed => 4,
        Error::Timeout => 3,
        Error::Io => 2,
        Error::Connect => 1,
        Error::Random | Error::ReservationExpired => 0,
    };
    if priority(candidate) > priority(current) {
        candidate
    } else {
        current
    }
}

async fn read_encoded_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    deadline: Duration,
) -> Result<Vec<u8>, Error> {
    timeout(deadline, async {
        let mut prefix = [0; 4];
        stream.read_exact(&mut prefix).await.map_err(Error::from)?;
        let frame_len = u32::from_be_bytes(prefix) as usize;
        if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&frame_len) {
            return Err(Error::Malformed);
        }
        let mut encoded = vec![0; 4 + frame_len];
        encoded[..4].copy_from_slice(&prefix);
        stream
            .read_exact(&mut encoded[4..])
            .await
            .map_err(Error::from)?;
        Ok(encoded)
    })
    .await
    .map_err(|_| Error::Timeout)?
}

async fn write_encoded_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    encoded: &[u8],
    deadline: Duration,
) -> Result<(), Error> {
    timeout(deadline, stream.write_all(encoded))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::from)
}

fn fresh_nonzero() -> Result<[u8; 32], Error> {
    loop {
        let mut value = [0; 32];
        getrandom::fill(&mut value).map_err(|_| Error::Random)?;
        if value != ZERO {
            return Ok(value);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Malformed,
    Authentication,
    Protocol,
    Timeout,
    Connect,
    Io,
    Random,
    ReservationExpired,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Malformed => "malformed bootstrap frame",
            Self::Authentication => "bootstrap authentication failed",
            Self::Protocol => "invalid bootstrap conversation",
            Self::Timeout => "bootstrap deadline elapsed",
            Self::Connect => "bootstrap connection failed",
            Self::Io => "bootstrap I/O failed",
            Self::Random => "bootstrap random generation failed",
            Self::ReservationExpired => "bootstrap reservation expired",
        })
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

#[cfg(test)]
mod tests {
    use super::super::diagnostic::unstamped;
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::duplex;

    const VECTOR_URI: &str = "resonance://join/AgJ_AAABG1nAqAEC__8BAcCoAQIXcMsAcQUXcSAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const HELLO_HEX: &str = "000000795253423101713154ea822f1030724f708448988867202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f0000000000000000000000000000000000000000000000000000000000000000000000007b669c0184d752f740febd344b898cef91b50c4344d45cde42f730f412eadecd";
    const SHORT: Duration = Duration::from_millis(30);

    #[test]
    fn deterministic_hello_vector_is_exact() {
        let capability = vector_capability();
        let nonce = bytes(0x20);

        assert_eq!(
            encode(&Frame::hello(nonce), &capability).unwrap(),
            hex(HELLO_HEX)
        );
    }

    #[test]
    fn all_canonical_message_types_round_trip() {
        let capability = vector_capability();
        let nonce = bytes(1);
        let challenge = bytes(33);
        let frames = [
            Frame::hello(nonce),
            Frame::ready(nonce, challenge),
            Frame::offer(nonce, challenge, b"offer-sdp"),
            Frame::answer(nonce, challenge, b"answer-sdp"),
            Frame::busy(nonce),
            Frame::full(nonce),
            Frame::reject(nonce, challenge, RejectReason::MalformedSdp),
            Frame::reject(nonce, challenge, RejectReason::UnsupportedSdp),
            Frame::reject(nonce, challenge, RejectReason::LocalSetup),
        ];

        for frame in frames {
            let direction = frame.message_type.direction();
            assert_eq!(
                decode(
                    &encode(&frame, &capability).unwrap(),
                    &capability,
                    direction
                )
                .unwrap(),
                frame
            );
        }
    }

    #[test]
    fn wrong_direction_context_secret_tag_and_tampering_fail() {
        let capability = vector_capability();
        let frame = Frame::hello(bytes(1));
        let encoded = encode(&frame, &capability).unwrap();
        assert_eq!(
            decode(&encoded, &capability, Direction::MinterToJoiner),
            Err(Error::Malformed)
        );

        let wrong_secret = Capability::mint_test([endpoint(9_001)]).unwrap();
        assert_eq!(
            decode(&encoded, &wrong_secret, Direction::JoinerToMinter),
            Err(Error::Authentication)
        );

        for index in [8, 9, 25, 57, 92, encoded.len() - 1] {
            let mut tampered = encoded.clone();
            tampered[index] ^= 1;
            assert!(decode(&tampered, &capability, Direction::JoinerToMinter).is_err());
        }

        let mut status = encode(&Frame::busy(bytes(1)), &capability).unwrap();
        status[8] = MessageType::Full as u8;
        assert_eq!(
            decode(&status, &capability, Direction::MinterToJoiner),
            Err(Error::Authentication)
        );

        let mut offer = encode(
            &Frame::offer(bytes(1), bytes(33), b"authenticated payload"),
            &capability,
        )
        .unwrap();
        offer[93] ^= 1;
        assert_eq!(
            decode(&offer, &capability, Direction::JoinerToMinter),
            Err(Error::Authentication)
        );

        let mut wrong_context = encoded.clone();
        wrong_context[9] ^= 1;
        resign(&mut wrong_context, &capability, Direction::JoinerToMinter);
        assert_eq!(
            decode(&wrong_context, &capability, Direction::JoinerToMinter),
            Err(Error::Authentication)
        );
    }

    #[test]
    fn malformed_types_fields_payloads_and_lengths_are_rejected() {
        let capability = vector_capability();
        let nonce = bytes(1);
        let challenge = bytes(33);
        let invalid = [
            Frame::new(MessageType::Hello, ZERO, ZERO, vec![]),
            Frame::new(MessageType::Hello, nonce, challenge, vec![]),
            Frame::new(MessageType::Ready, nonce, ZERO, vec![]),
            Frame::new(MessageType::Offer, nonce, challenge, vec![]),
            Frame::new(MessageType::Busy, nonce, challenge, vec![]),
            Frame::new(MessageType::Full, nonce, ZERO, vec![1]),
            Frame::new(MessageType::Reject, nonce, challenge, vec![0]),
            Frame::new(MessageType::Reject, nonce, challenge, vec![1, 2]),
        ];
        for frame in invalid {
            assert_eq!(encode(&frame, &capability), Err(Error::Malformed));
        }

        let encoded = encode(&Frame::hello(nonce), &capability).unwrap();
        for length in [0, 3, encoded.len() - 1] {
            assert_eq!(
                decode(&encoded[..length], &capability, Direction::JoinerToMinter),
                Err(Error::Malformed)
            );
        }
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert_eq!(
            decode(&trailing, &capability, Direction::JoinerToMinter),
            Err(Error::Malformed)
        );
        let mut oversized = encoded.clone();
        oversized[..4].copy_from_slice(&((MAX_FRAME_LEN + 1) as u32).to_be_bytes());
        assert_eq!(
            decode(&oversized, &capability, Direction::JoinerToMinter),
            Err(Error::Malformed)
        );
        let mut mismatch = encoded.clone();
        mismatch[89..93].copy_from_slice(&1_u32.to_be_bytes());
        assert_eq!(
            decode(&mismatch, &capability, Direction::JoinerToMinter),
            Err(Error::Malformed)
        );
        let mut unknown = encoded;
        unknown[8] = 8;
        assert_eq!(
            decode(&unknown, &capability, Direction::JoinerToMinter),
            Err(Error::Malformed)
        );
    }

    #[test]
    fn reservation_deadline_begins_when_unarmed_reservation_is_armed() {
        let admission = Admission::new();
        let hello_at = Instant::now();
        let mut reservation = ready(admission.admit(hello_at));

        assert_eq!(admission.status(hello_at), AdmissionStatus::Reserved);
        assert!(matches!(
            admission.admit(hello_at + Duration::from_secs(100)),
            AdmissionDecision::Busy
        ));

        let armed_at = hello_at + Duration::from_secs(100);
        let lease = reservation.arm(armed_at, Duration::from_secs(10)).unwrap();
        assert_eq!(lease.deadline(), armed_at + Duration::from_secs(10));
        assert_eq!(reservation.lease(), lease);
        assert!(matches!(
            admission.admit(lease.deadline() - Duration::from_nanos(1)),
            AdmissionDecision::Busy
        ));
        let replacement = ready(admission.admit(lease.deadline()));
        drop(reservation);
        assert_eq!(
            admission.status(lease.deadline()),
            AdmissionStatus::Reserved
        );
        drop(replacement);
    }

    #[test]
    fn lease_identity_includes_opaque_generation_and_exact_deadline() {
        let admission = Admission::new();
        let armed_at = Instant::now();
        let mut first = ready(admission.admit(armed_at));
        let first_lease = first.arm(armed_at, Duration::from_secs(10)).unwrap();
        drop(first);
        let mut second = ready(admission.admit(armed_at));
        let second_lease = second.arm(armed_at, Duration::from_secs(10)).unwrap();

        assert_eq!(first_lease.deadline(), second_lease.deadline());
        assert_ne!(first_lease, second_lease);
        assert_eq!(first_lease, first_lease);
        assert_eq!(format!("{first_lease:?}"), "ReservationLease(<redacted>)");
    }

    #[test]
    fn stale_reservations_cannot_release_or_commit_replacement() {
        let admission = Admission::new();
        let start = Instant::now();
        let mut stale = ready(admission.admit(start));
        let stale_lease = stale.arm(start, Duration::from_secs(10)).unwrap();
        let mut replacement = ready(admission.admit(stale_lease.deadline()));
        replacement
            .arm(stale_lease.deadline(), Duration::from_secs(10))
            .unwrap();

        assert!(matches!(
            stale.commit(stale_lease.deadline()),
            Err(Error::ReservationExpired)
        ));
        assert_eq!(
            admission.status(stale_lease.deadline()),
            AdmissionStatus::Reserved
        );
        let occupancy = replacement
            .commit(stale_lease.deadline() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            admission.status(stale_lease.deadline() + Duration::from_secs(1)),
            AdmissionStatus::Occupied
        );
        assert!(matches!(
            admission.admit(stale_lease.deadline() + Duration::from_secs(20)),
            AdmissionDecision::Full
        ));
        drop(occupancy);

        let mut unarmed = ready(admission.admit(stale_lease.deadline()));
        assert!(matches!(
            unarmed.commit(stale_lease.deadline()),
            Err(Error::ReservationExpired)
        ));
        unarmed = ready(admission.admit(stale_lease.deadline()));
        drop(unarmed);
        assert_eq!(
            admission.status(stale_lease.deadline()),
            AdmissionStatus::Vacant
        );
    }

    #[tokio::test]
    async fn authentication_precedes_utf8_and_sdp_consumer() {
        let capability = vector_capability();
        let admission = Admission::new();
        let minter = test_minter(capability.clone(), admission.clone());
        let called = Arc::new(AtomicBool::new(false));
        let spy = Arc::clone(&called);
        let (mut client, server) = duplex(4096);
        let task = tokio::spawn(async move {
            minter
                .handle(server, move |_, _| async move {
                    spy.store(true, Ordering::SeqCst);
                    Ok("answer".to_owned())
                })
                .await
        });

        let nonce = bytes(1);
        write_raw(
            &mut client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let ready = read_raw(&mut client).await;
        let ready = decode(&ready, &capability, Direction::MinterToJoiner).unwrap();

        let invalid_utf8 = Frame::offer(nonce, ready.challenge, &[0xff]);
        let mut unauthenticated = encode(&invalid_utf8, &capability).unwrap();
        *unauthenticated.last_mut().unwrap() ^= 1;
        write_raw(&mut client, &unauthenticated).await;
        assert!(matches!(task.await.unwrap(), Err(Error::Authentication)));
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);

        let minter = test_minter(capability.clone(), admission.clone());
        let called = Arc::new(AtomicBool::new(false));
        let spy = Arc::clone(&called);
        let (mut client, server) = duplex(4096);
        let task = tokio::spawn(async move {
            minter
                .handle(server, move |_, _| async move {
                    spy.store(true, Ordering::SeqCst);
                    Ok("answer".to_owned())
                })
                .await
        });
        write_raw(
            &mut client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let ready = decode(
            &read_raw(&mut client).await,
            &capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        write_raw(
            &mut client,
            &encode(&Frame::offer(nonce, ready.challenge, &[0xff]), &capability).unwrap(),
        )
        .await;
        let reject = decode(
            &read_raw(&mut client).await,
            &capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        assert_eq!(reject.payload, vec![RejectReason::MalformedSdp as u8]);
        assert!(matches!(
            task.await.unwrap().unwrap(),
            MinterOutcome::Rejected(RejectReason::MalformedSdp)
        ));
        assert!(!called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn type_nonce_and_challenge_substitution_precede_consumer() {
        let capability = vector_capability();
        for substitution in 0..3 {
            let admission = Admission::new();
            let minter = test_minter(capability.clone(), admission.clone());
            let called = Arc::new(AtomicBool::new(false));
            let spy = Arc::clone(&called);
            let (mut client, server) = duplex(4096);
            let task = tokio::spawn(async move {
                minter
                    .handle(server, move |_, _| async move {
                        spy.store(true, Ordering::SeqCst);
                        Ok("answer".to_owned())
                    })
                    .await
            });
            let nonce = bytes(1);
            write_raw(
                &mut client,
                &encode(&Frame::hello(nonce), &capability).unwrap(),
            )
            .await;
            let ready = decode(
                &read_raw(&mut client).await,
                &capability,
                Direction::MinterToJoiner,
            )
            .unwrap();
            let substituted = match substitution {
                0 => Frame::hello(nonce),
                1 => Frame::offer(bytes(2), ready.challenge, b"offer"),
                _ => Frame::offer(nonce, bytes(34), b"offer"),
            };
            write_raw(&mut client, &encode(&substituted, &capability).unwrap()).await;
            assert!(matches!(task.await.unwrap(), Err(Error::Protocol)));
            assert!(!called.load(Ordering::SeqCst));
            assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
        }
    }

    #[tokio::test]
    async fn stale_offer_replay_fails_before_consumer() {
        let capability = vector_capability();
        let admission = Admission::new();
        let nonce = bytes(1);
        let (captured, first) = complete_client_offer(&capability, &admission, nonce).await;
        drop(first);

        let minter = test_minter(capability.clone(), admission.clone());
        let called = Arc::new(AtomicBool::new(false));
        let spy = Arc::clone(&called);
        let (mut client, server) = duplex(4096);
        let task = tokio::spawn(async move {
            minter
                .handle(server, move |_, _| async move {
                    spy.store(true, Ordering::SeqCst);
                    Ok("answer".to_owned())
                })
                .await
        });
        write_raw(
            &mut client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let _ = read_raw(&mut client).await;
        write_raw(&mut client, &captured).await;

        assert!(matches!(task.await.unwrap(), Err(Error::Protocol)));
        assert!(!called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn busy_is_retryable_and_full_is_terminal() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let capability = Capability::mint_test([v4(endpoint)]).unwrap();
        let admission = Admission::new();
        let mut reservation = ready(admission.admit(Instant::now()));
        reservation
            .arm(Instant::now(), Duration::from_secs(1))
            .unwrap();
        let server = BootstrapServer::with_settings(
            listener,
            capability.clone(),
            admission.clone(),
            test_settings(),
        );
        let server_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|_, _| async { Ok("unused".to_owned()) })
                .await
        });
        let joiner = test_joiner(capability.clone());
        assert!(matches!(
            joiner.offer("offer".to_owned()).await.value.unwrap(),
            JoinOutcome::Busy
        ));
        assert!(matches!(
            server_task.await.unwrap().unwrap(),
            MinterOutcome::Busy
        ));

        let _occupancy = reservation.commit(Instant::now()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let capability = Capability::mint_test([v4(endpoint)]).unwrap();
        let server = BootstrapServer::with_settings(
            listener,
            capability.clone(),
            admission,
            test_settings(),
        );
        let server_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|_, _| async { Ok("unused".to_owned()) })
                .await
        });
        assert!(matches!(
            test_joiner(capability)
                .offer("offer".to_owned())
                .await
                .value
                .unwrap(),
            JoinOutcome::Full
        ));
        assert!(matches!(
            server_task.await.unwrap().unwrap(),
            MinterOutcome::Full
        ));
    }

    #[tokio::test]
    async fn authenticated_handler_reject_releases_reservation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let capability = Capability::mint_test([v4(endpoint)]).unwrap();
        let admission = Admission::new();
        let server = BootstrapServer::with_settings(
            listener,
            capability.clone(),
            admission.clone(),
            test_settings(),
        );
        let server_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|_, _| async { Err(RejectReason::UnsupportedSdp) })
                .await
        });

        assert!(matches!(
            test_joiner(capability)
                .offer("offer".to_owned())
                .await
                .value
                .unwrap(),
            JoinOutcome::Rejected(RejectReason::UnsupportedSdp)
        ));
        assert!(matches!(
            server_task.await.unwrap().unwrap(),
            MinterOutcome::Rejected(RejectReason::UnsupportedSdp)
        ));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
    }

    #[tokio::test]
    async fn decoy_endpoint_cannot_preempt_a_valid_authenticated_conversation() {
        let decoy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let valid_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let decoy_endpoint = decoy_listener.local_addr().unwrap();
        let valid_endpoint = valid_listener.local_addr().unwrap();
        let capability = Capability::mint_test([v4(decoy_endpoint), v4(valid_endpoint)]).unwrap();
        let decoy_capability = capability.clone();
        let decoy_seen = Arc::new(tokio::sync::Notify::new());
        let decoy_signal = decoy_seen.clone();
        let decoy = tokio::spawn(async move {
            let (mut stream, _) = decoy_listener.accept().await.unwrap();
            let hello = read_encoded_frame(&mut stream, Duration::from_millis(200))
                .await
                .unwrap();
            decode(&hello, &decoy_capability, Direction::JoinerToMinter).unwrap();
            decoy_signal.notify_one();
            std::future::pending::<()>().await;
        });

        let server = BootstrapServer::with_settings(
            valid_listener,
            capability.clone(),
            Admission::new(),
            test_settings(),
        );
        let valid = tokio::spawn(async move {
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|offer, _| async move {
                    decoy_seen.notified().await;
                    assert_eq!(offer, "authenticated offer");
                    Ok("authenticated answer".to_owned())
                })
                .await
        });

        let outcome = test_joiner(capability)
            .offer("authenticated offer".to_owned())
            .await
            .value
            .unwrap();

        assert_eq!(outcome.into_answer().unwrap(), "authenticated answer");
        assert!(matches!(
            valid.await.unwrap().unwrap(),
            MinterOutcome::Answered(_)
        ));
        decoy.abort();
    }

    #[tokio::test]
    async fn parallel_endpoint_attempts_use_distinct_nonzero_nonces() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let capability = Capability::mint_test([
            v4(first.local_addr().unwrap()),
            v4(second.local_addr().unwrap()),
        ])
        .unwrap();
        let serve = |listener: TcpListener, capability: Capability| async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = decode(
                &read_encoded_frame(&mut stream, Duration::from_millis(200))
                    .await
                    .unwrap(),
                &capability,
                Direction::JoinerToMinter,
            )
            .unwrap();
            write_encoded_frame(
                &mut stream,
                &encode(&Frame::full(hello.nonce), &capability).unwrap(),
                Duration::from_millis(200),
            )
            .await
            .unwrap();
            hello.nonce
        };
        let first_server = tokio::spawn(serve(first, capability.clone()));
        let second_server = tokio::spawn(serve(second, capability.clone()));

        assert!(matches!(
            test_joiner(capability)
                .offer("authenticated offer".to_owned())
                .await
                .value
                .unwrap(),
            JoinOutcome::Full
        ));
        let first_nonce = first_server.await.unwrap();
        let second_nonce = second_server.await.unwrap();
        assert_ne!(first_nonce, ZERO);
        assert_ne!(second_nonce, ZERO);
        assert_ne!(first_nonce, second_nonce);
    }

    #[tokio::test]
    async fn sibling_busy_does_not_preempt_the_reserved_endpoint_answer() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let capability = Capability::mint_test([
            v4(first.local_addr().unwrap()),
            v4(second.local_addr().unwrap()),
        ])
        .unwrap();
        let admission = Admission::new();
        let limit = ConnectionLimit::new();
        let servers = [first, second].map(|listener| {
            BootstrapServer::with_connection_limit(
                listener,
                capability.clone(),
                admission.clone(),
                limit.clone(),
            )
        });
        let tasks = servers.map(|server| {
            tokio::spawn(async move {
                let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                    panic!("connection expected")
                };
                connection
                    .handle(|_, _| async { Ok("authenticated answer".to_owned()) })
                    .await
                    .unwrap()
            })
        });

        let outcome = test_joiner(capability)
            .offer("authenticated offer".to_owned())
            .await
            .value
            .unwrap();

        assert_eq!(outcome.into_answer().unwrap(), "authenticated answer");
        let [first_task, second_task] = tasks;
        let outcomes = [first_task.await.unwrap(), second_task.await.unwrap()];
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, MinterOutcome::Answered(_)))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, MinterOutcome::Busy))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn ready_path_failure_outweighs_sibling_busy() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let capability = Capability::mint_test([
            v4(first.local_addr().unwrap()),
            v4(second.local_addr().unwrap()),
        ])
        .unwrap();
        let admission = Admission::new();
        let mut settings = test_settings();
        settings.reservation_timeout = Duration::from_millis(100);
        let first_server =
            BootstrapServer::with_settings(first, capability.clone(), admission.clone(), settings);
        let second_server =
            BootstrapServer::with_settings(second, capability.clone(), admission, settings);
        let reserved = Arc::new(tokio::sync::Notify::new());
        let signal = reserved.clone();
        let first_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = first_server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|_, _| async move {
                    signal.notify_one();
                    std::future::pending::<Result<String, RejectReason>>().await
                })
                .await
        });
        let second_task = tokio::spawn(async move {
            reserved.notified().await;
            let Accepted::Connection(connection) = second_server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|_, _| async { Ok("unexpected answer".to_owned()) })
                .await
        });

        let outcome = test_joiner_with_settings(capability, settings)
            .offer("authenticated offer".to_owned())
            .await
            .value;

        assert!(matches!(outcome, Err(Error::Timeout | Error::Io)));
        assert!(matches!(first_task.await.unwrap(), Err(Error::Timeout)));
        assert!(matches!(
            second_task.await.unwrap().unwrap(),
            MinterOutcome::Busy
        ));
    }

    #[tokio::test]
    async fn winner_is_named_without_waiting_for_a_silent_endpoint() {
        let refused_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let answering_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let refused = v4(refused_listener.local_addr().unwrap());
        let silent = v4(silent_listener.local_addr().unwrap());
        let answering = v4(answering_listener.local_addr().unwrap());
        drop(refused_listener);
        let capability = Capability::mint_test([refused, silent, answering]).unwrap();
        let (silent_accepted, accepted) = tokio::sync::oneshot::channel();
        let silent_task = tokio::spawn(async move {
            let (mut stream, _) = silent_listener.accept().await.unwrap();
            silent_accepted.send(()).unwrap();
            stream.read_to_end(&mut Vec::new()).await
        });
        let server = BootstrapServer::with_settings(
            answering_listener,
            capability.clone(),
            Admission::new(),
            test_settings(),
        );
        let server_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|_, _| async {
                    accepted.await.unwrap();
                    Ok("authenticated answer".to_owned())
                })
                .await
        });
        let patient = Settings {
            max_open_connections: 8,
            connect_timeout: Duration::from_secs(10),
            io_timeout: Duration::from_secs(10),
            reservation_timeout: Duration::from_secs(10),
        };

        let started = Instant::now();
        let Diagnosed { value, diagnostics } =
            test_joiner_with_settings(capability.clone(), patient)
                .offer("authenticated offer".to_owned())
                .await;

        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            value.unwrap().into_answer().unwrap(),
            "authenticated answer"
        );
        assert_eq!(
            unstamped(&diagnostics),
            [
                Diagnostic::JoinEndpoint {
                    endpoint: refused,
                    outcome: EndpointOutcome::Refused,
                },
                Diagnostic::BootstrapResult(BootstrapResult::Answer(answering)),
            ]
        );
        assert!(matches!(
            server_task.await.unwrap().unwrap(),
            MinterOutcome::Answered(_)
        ));
        timeout(Duration::from_secs(1), silent_task)
            .await
            .expect("the silent connection stayed open after the winner answered")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn every_refused_endpoint_is_recorded_before_an_unreachable_result() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let capability = Capability::mint_test([
            v4(first.local_addr().unwrap()),
            v4(second.local_addr().unwrap()),
        ])
        .unwrap();
        drop((first, second));

        let Diagnosed { value, diagnostics } = test_joiner(capability.clone())
            .offer("offer".to_owned())
            .await;
        let diagnostics = unstamped(&diagnostics);

        assert!(matches!(value, Err(Error::Connect)));
        let endpoints = capability.endpoints();
        assert_eq!(diagnostics.len(), endpoints.len() + 1);
        for endpoint in endpoints {
            assert!(diagnostics.contains(&Diagnostic::JoinEndpoint {
                endpoint: *endpoint,
                outcome: EndpointOutcome::Refused,
            }));
        }
        assert_eq!(
            diagnostics.last(),
            Some(&Diagnostic::BootstrapResult(BootstrapResult::Unreachable))
        );
    }

    #[tokio::test]
    async fn successful_authenticated_offer_answer_uses_real_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let capability = Capability::mint_test([v4(endpoint)]).unwrap();
        let admission = Admission::new();
        let server = BootstrapServer::with_settings(
            listener,
            capability.clone(),
            admission.clone(),
            test_settings(),
        );
        let handler_lease = Arc::new(Mutex::new(None));
        let seen_lease = Arc::clone(&handler_lease);
        let server_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(|offer, lease| async move {
                    assert_eq!(offer, "authenticated offer");
                    *seen_lease.lock().unwrap() = Some(lease);
                    Ok("authenticated answer".to_owned())
                })
                .await
        });

        let before = Instant::now();
        let outcome = test_joiner(capability)
            .offer("authenticated offer".to_owned())
            .await
            .value
            .unwrap();
        let after = Instant::now();
        let JoinOutcome::Answer(answer) = outcome else {
            panic!("answer expected")
        };
        let (answer, readiness_deadline) = answer.into_parts();
        assert_eq!(answer, "authenticated answer");
        assert!(readiness_deadline >= before + Duration::from_secs(1));
        assert!(readiness_deadline <= after + Duration::from_secs(1));
        let MinterOutcome::Answered(reservation) = server_task.await.unwrap().unwrap() else {
            panic!("answer expected")
        };
        assert_eq!(Some(reservation.lease()), *handler_lease.lock().unwrap());
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Reserved);
        let _occupancy = reservation.commit(Instant::now()).unwrap();
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Occupied);
    }

    #[tokio::test]
    async fn ready_write_holds_an_unarmed_reservation_until_cancelled() {
        let capability = vector_capability();
        let admission = Admission::new();
        let minter = Minter {
            capability: capability.clone(),
            admission: admission.clone(),
            settings: short_settings(),
        };
        let (mut client, server) = duplex(1);
        let task = tokio::spawn(async move {
            minter
                .handle(server, |_, _| async { Ok("answer".to_owned()) })
                .await
        });

        write_raw(
            &mut client,
            &encode(&Frame::hello(bytes(1)), &capability).unwrap(),
        )
        .await;
        tokio::task::yield_now().await;
        let far_future = Instant::now() + Duration::from_secs(100);
        assert!(matches!(
            admission.admit(far_future),
            AdmissionDecision::Busy
        ));

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(admission.status(far_future), AdmissionStatus::Vacant);
    }

    #[tokio::test]
    async fn ready_write_timeout_releases_its_unarmed_reservation() {
        let capability = vector_capability();
        let admission = Admission::new();
        let minter = Minter {
            capability: capability.clone(),
            admission: admission.clone(),
            settings: short_settings(),
        };
        let (mut client, server) = duplex(1);
        let task = tokio::spawn(async move {
            minter
                .handle(server, |_, _| async { Ok("answer".to_owned()) })
                .await
        });

        write_raw(
            &mut client,
            &encode(&Frame::hello(bytes(1)), &capability).unwrap(),
        )
        .await;
        assert!(matches!(task.await.unwrap(), Err(Error::Timeout)));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
    }

    #[tokio::test]
    async fn handler_crossing_lease_is_cancelled_without_an_answer() {
        let capability = vector_capability();
        let admission = Admission::new();
        let minter = Minter {
            capability: capability.clone(),
            admission: admission.clone(),
            settings: short_settings(),
        };
        let started = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let handler_started = Arc::clone(&started);
        let handler_cancelled = Arc::clone(&cancelled);
        let (mut client, server) = duplex(4096);
        let task = tokio::spawn(async move {
            minter
                .handle(server, move |_, _| async move {
                    handler_started.store(true, Ordering::SeqCst);
                    let _drop = DropSpy(handler_cancelled);
                    std::future::pending::<()>().await;
                    Ok("answer".to_owned())
                })
                .await
        });

        let nonce = bytes(1);
        write_raw(
            &mut client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let ready_frame = decode(
            &read_raw(&mut client).await,
            &capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        write_raw(
            &mut client,
            &encode(
                &Frame::offer(nonce, ready_frame.challenge, b"authenticated offer"),
                &capability,
            )
            .unwrap(),
        )
        .await;

        assert!(matches!(task.await.unwrap(), Err(Error::Timeout)));
        assert!(started.load(Ordering::SeqCst));
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(read_encoded_frame(&mut client, SHORT).await.is_err());
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
        let replacement = ready(admission.admit(Instant::now()));
        drop(replacement);
    }

    #[tokio::test]
    async fn offer_and_answer_completion_are_bounded_by_the_lease() {
        let mut settings = short_settings();
        settings.io_timeout = Duration::from_millis(200);
        let capability = vector_capability();

        let admission = Admission::new();
        let minter = Minter {
            capability: capability.clone(),
            admission: admission.clone(),
            settings,
        };
        let (mut client, server) = duplex(4096);
        let task = tokio::spawn(async move {
            minter
                .handle(server, |_, _| async { Ok("answer".to_owned()) })
                .await
        });
        write_raw(
            &mut client,
            &encode(&Frame::hello(bytes(1)), &capability).unwrap(),
        )
        .await;
        let _ = read_raw(&mut client).await;
        assert!(matches!(task.await.unwrap(), Err(Error::Timeout)));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);

        let admission = Admission::new();
        let minter = Minter {
            capability: capability.clone(),
            admission: admission.clone(),
            settings,
        };
        let (mut client, server) = duplex(128);
        let task = tokio::spawn(async move {
            minter
                .handle(server, |_, _| async { Ok("a".repeat(MAX_PAYLOAD_LEN)) })
                .await
        });
        let nonce = bytes(2);
        write_raw(
            &mut client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let ready_frame = decode(
            &read_raw(&mut client).await,
            &capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        write_raw(
            &mut client,
            &encode(
                &Frame::offer(nonce, ready_frame.challenge, b"offer"),
                &capability,
            )
            .unwrap(),
        )
        .await;

        assert!(matches!(task.await.unwrap(), Err(Error::Timeout)));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
    }

    #[tokio::test]
    async fn real_tcp_rejects_credentials_and_transcript_before_handler_or_admission() {
        let settings = short_settings();

        let admission = Admission::new();
        let (server, _capability, endpoint) = loopback_server(admission.clone(), settings).await;
        let called = Arc::new(AtomicBool::new(false));
        let task = spawn_spy_connection(server, Arc::clone(&called));
        let wrong_capability = Capability::mint_test([v4(endpoint)]).unwrap();
        assert!(
            test_joiner_with_settings(wrong_capability, settings)
                .offer("offer".to_owned())
                .await
                .value
                .is_err()
        );
        assert!(matches!(task.await.unwrap(), Err(Error::Authentication)));
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);

        for wrong_context in [false, true] {
            let admission = Admission::new();
            let (server, capability, endpoint) = loopback_server(admission.clone(), settings).await;
            let called = Arc::new(AtomicBool::new(false));
            let task = spawn_spy_connection(server, Arc::clone(&called));
            let mut client = TcpStream::connect(endpoint).await.unwrap();
            let mut hello = encode(&Frame::hello(bytes(1)), &capability).unwrap();
            if wrong_context {
                hello[9] ^= 1;
                resign(&mut hello, &capability, Direction::JoinerToMinter);
            } else {
                *hello.last_mut().unwrap() ^= 1;
            }
            write_raw(&mut client, &hello).await;

            assert!(matches!(task.await.unwrap(), Err(Error::Authentication)));
            assert!(!called.load(Ordering::SeqCst));
            assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
        }

        let admission = Admission::new();
        let (server, capability, endpoint) = loopback_server(admission.clone(), settings).await;
        let called = Arc::new(AtomicBool::new(false));
        let task = spawn_spy_connection(server, Arc::clone(&called));
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        let nonce = bytes(1);
        write_raw(
            &mut client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let ready = decode(
            &read_raw(&mut client).await,
            &capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        write_raw(
            &mut client,
            &encode(
                &Frame::offer(nonce, bytes(99), b"substituted transcript"),
                &capability,
            )
            .unwrap(),
        )
        .await;

        assert_ne!(ready.challenge, bytes(99));
        assert!(matches!(task.await.unwrap(), Err(Error::Protocol)));
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
    }

    #[tokio::test]
    async fn real_tcp_truncation_oversize_and_stall_cancel_connections() {
        let mut settings = short_settings();
        settings.reservation_timeout = Duration::from_millis(200);

        let admission = Admission::new();
        let (server, capability, endpoint) = loopback_server(admission.clone(), settings).await;
        let called = Arc::new(AtomicBool::new(false));
        let task = spawn_spy_connection(server, Arc::clone(&called));
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        let hello = encode(&Frame::hello(bytes(1)), &capability).unwrap();
        client.write_all(&hello[..hello.len() / 2]).await.unwrap();
        client.shutdown().await.unwrap();
        assert!(matches!(task.await.unwrap(), Err(Error::Io)));
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);

        let admission = Admission::new();
        let (server, _, endpoint) = loopback_server(admission.clone(), settings).await;
        let called = Arc::new(AtomicBool::new(false));
        let task = spawn_spy_connection(server, Arc::clone(&called));
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        client
            .write_all(&((MAX_FRAME_LEN + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        assert!(matches!(task.await.unwrap(), Err(Error::Malformed)));
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);

        let admission = Admission::new();
        let (server, capability, endpoint) = loopback_server(admission.clone(), settings).await;
        let called = Arc::new(AtomicBool::new(false));
        let task = spawn_spy_connection(server, Arc::clone(&called));
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        write_raw(
            &mut client,
            &encode(&Frame::hello(bytes(1)), &capability).unwrap(),
        )
        .await;
        let _ = read_raw(&mut client).await;

        assert!(matches!(task.await.unwrap(), Err(Error::Timeout)));
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
    }

    #[tokio::test]
    async fn real_tcp_captured_offer_cannot_cross_connections() {
        let settings = test_settings();
        let admission = Admission::new();
        let (server, capability, endpoint) = loopback_server(admission.clone(), settings).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = Arc::clone(&calls);
        let first_server = Arc::clone(&server);
        let first_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = first_server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(move |_, _| async move {
                    first_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("answer".to_owned())
                })
                .await
        });
        let nonce = bytes(1);
        let mut first_client = TcpStream::connect(endpoint).await.unwrap();
        write_raw(
            &mut first_client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let first_ready = decode(
            &read_raw(&mut first_client).await,
            &capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        let captured = encode(
            &Frame::offer(nonce, first_ready.challenge, b"captured offer"),
            &capability,
        )
        .unwrap();
        write_raw(&mut first_client, &captured).await;
        let _ = read_raw(&mut first_client).await;
        let MinterOutcome::Answered(first_reservation) = first_task.await.unwrap().unwrap() else {
            panic!("answer expected")
        };
        drop(first_reservation);

        let replay_calls = Arc::clone(&calls);
        let replay_server = Arc::clone(&server);
        let replay_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = replay_server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(move |_, _| async move {
                    replay_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("second answer".to_owned())
                })
                .await
        });
        let mut replay_client = TcpStream::connect(endpoint).await.unwrap();
        write_raw(
            &mut replay_client,
            &encode(&Frame::hello(nonce), &capability).unwrap(),
        )
        .await;
        let second_ready = decode(
            &read_raw(&mut replay_client).await,
            &capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        assert_ne!(first_ready.challenge, second_ready.challenge);
        write_raw(&mut replay_client, &captured).await;

        assert!(matches!(replay_task.await.unwrap(), Err(Error::Protocol)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Vacant);
    }

    #[tokio::test]
    async fn real_tcp_waiting_holder_succeeds_after_answered_lease_expires() {
        let mut settings = test_settings();
        settings.reservation_timeout = Duration::from_millis(200);
        let admission = Admission::new();
        let (server, capability, _) = loopback_server(admission.clone(), settings).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let joiner = test_joiner_with_settings(capability, settings);

        let first_calls = Arc::clone(&calls);
        let first_server = Arc::clone(&server);
        let first_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = first_server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(move |_, _| async move {
                    first_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("first answer".to_owned())
                })
                .await
        });
        assert_eq!(
            joiner
                .offer("first offer".to_owned())
                .await
                .value
                .unwrap()
                .into_answer(),
            Some("first answer".to_owned())
        );
        let MinterOutcome::Answered(first_reservation) = first_task.await.unwrap().unwrap() else {
            panic!("answer expected")
        };
        let first_lease = first_reservation.lease();

        let busy_calls = Arc::clone(&calls);
        let busy_server = Arc::clone(&server);
        let busy_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = busy_server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(move |_, _| async move {
                    busy_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("forbidden answer".to_owned())
                })
                .await
        });
        assert!(matches!(
            joiner
                .offer("waiting offer".to_owned())
                .await
                .value
                .unwrap(),
            JoinOutcome::Busy
        ));
        assert!(matches!(
            busy_task.await.unwrap().unwrap(),
            MinterOutcome::Busy
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tokio::time::sleep(
            first_lease
                .deadline()
                .saturating_duration_since(Instant::now())
                + Duration::from_millis(2),
        )
        .await;
        let replacement_calls = Arc::clone(&calls);
        let replacement_server = Arc::clone(&server);
        let replacement_task = tokio::spawn(async move {
            let Accepted::Connection(connection) = replacement_server.accept().await.unwrap()
            else {
                panic!("connection expected")
            };
            connection
                .handle(move |_, _| async move {
                    replacement_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("replacement answer".to_owned())
                })
                .await
        });
        assert_eq!(
            joiner
                .offer("waiting offer".to_owned())
                .await
                .value
                .unwrap()
                .into_answer(),
            Some("replacement answer".to_owned())
        );
        let MinterOutcome::Answered(replacement) = replacement_task.await.unwrap().unwrap() else {
            panic!("answer expected")
        };

        assert_ne!(first_lease, replacement.lease());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Reserved);
        assert!(matches!(
            first_reservation.commit(Instant::now()),
            Err(Error::ReservationExpired)
        ));
        let _occupancy = replacement.commit(Instant::now()).unwrap();
        assert_eq!(admission.status(Instant::now()), AdmissionStatus::Occupied);
    }

    #[tokio::test]
    async fn ninth_open_connection_is_closed_at_capacity() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let capability = Capability::mint_test([v4(endpoint)]).unwrap();
        let server =
            BootstrapServer::with_settings(listener, capability, Admission::new(), test_settings());
        let mut clients = Vec::new();
        let mut accepted = Vec::new();
        for _ in 0..8 {
            clients.push(TcpStream::connect(endpoint).await.unwrap());
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            accepted.push(connection);
        }

        let mut ninth = TcpStream::connect(endpoint).await.unwrap();
        assert!(matches!(server.accept().await.unwrap(), Accepted::Capacity));
        let mut byte = [0];
        assert_eq!(
            timeout(SHORT, ninth.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(accepted.len(), 8);
        assert_eq!(clients.len(), 8);
    }

    #[tokio::test]
    async fn truncated_oversized_and_stalled_reads_are_bounded() {
        let (mut writer, mut reader) = duplex(128);
        writer.write_all(&10_u32.to_be_bytes()).await.unwrap();
        assert_eq!(
            read_encoded_frame(&mut reader, SHORT).await,
            Err(Error::Malformed)
        );

        let (mut writer, mut reader) = duplex(128);
        writer
            .write_all(&((MAX_FRAME_LEN + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        assert_eq!(
            read_encoded_frame(&mut reader, SHORT).await,
            Err(Error::Malformed)
        );

        let (_writer, mut reader) = duplex(1);
        assert_eq!(
            read_encoded_frame(&mut reader, SHORT).await,
            Err(Error::Timeout)
        );

        let (mut writer, _reader) = duplex(1);
        assert_eq!(
            write_encoded_frame(&mut writer, &[0; 128], SHORT).await,
            Err(Error::Timeout)
        );
    }

    #[test]
    fn debug_and_display_redact_protocol_secrets() {
        let capability = vector_capability();
        let nonce = bytes(1);
        let challenge = bytes(33);
        let sdp = "v=0 secret-sdp";
        let frame = Frame::offer(nonce, challenge, sdp.as_bytes());
        let outcome = JoinOutcome::Answer(AuthenticatedAnswer {
            sdp: sdp.to_owned(),
            readiness_deadline: Instant::now(),
        });
        for rendered in [
            format!("{frame:?}"),
            frame.to_string(),
            format!("{outcome:?}"),
            outcome.to_string(),
            format!("{:?}", Joiner::new(capability.clone())),
            format!("{:?}", Minter::new(capability, Admission::new())),
        ] {
            assert!(!rendered.contains(sdp));
            assert!(!rendered.contains("01020304"));
            assert!(!rendered.contains("21222324"));
        }
    }

    struct DropSpy(Arc<AtomicBool>);

    impl Drop for DropSpy {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    async fn loopback_server(
        admission: Admission,
        settings: Settings,
    ) -> (Arc<BootstrapServer>, Capability, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let capability = Capability::mint_test([v4(endpoint)]).unwrap();
        let server =
            BootstrapServer::with_settings(listener, capability.clone(), admission, settings);
        (Arc::new(server), capability, endpoint)
    }

    fn spawn_spy_connection(
        server: Arc<BootstrapServer>,
        called: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<Result<MinterOutcome, Error>> {
        tokio::spawn(async move {
            let Accepted::Connection(connection) = server.accept().await.unwrap() else {
                panic!("connection expected")
            };
            connection
                .handle(move |_, _| async move {
                    called.store(true, Ordering::SeqCst);
                    Ok("answer".to_owned())
                })
                .await
        })
    }

    async fn complete_client_offer(
        capability: &Capability,
        admission: &Admission,
        nonce: [u8; 32],
    ) -> (Vec<u8>, Reservation) {
        let minter = test_minter(capability.clone(), admission.clone());
        let (mut client, server) = duplex(4096);
        let task = tokio::spawn(async move {
            minter
                .handle(server, |_, _| async { Ok("answer".to_owned()) })
                .await
        });
        write_raw(
            &mut client,
            &encode(&Frame::hello(nonce), capability).unwrap(),
        )
        .await;
        let ready = decode(
            &read_raw(&mut client).await,
            capability,
            Direction::MinterToJoiner,
        )
        .unwrap();
        let offer = encode(
            &Frame::offer(nonce, ready.challenge, b"captured offer"),
            capability,
        )
        .unwrap();
        write_raw(&mut client, &offer).await;
        let _ = read_raw(&mut client).await;
        let MinterOutcome::Answered(reservation) = task.await.unwrap().unwrap() else {
            panic!("answer expected")
        };
        (offer, reservation)
    }

    fn ready(decision: AdmissionDecision) -> Reservation {
        let AdmissionDecision::Ready(reservation) = decision else {
            panic!("reservation expected")
        };
        reservation
    }

    fn vector_capability() -> Capability {
        Capability::parse(VECTOR_URI).unwrap()
    }

    fn endpoint(port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port)
    }

    fn v4(address: SocketAddr) -> SocketAddrV4 {
        match address {
            SocketAddr::V4(address) => address,
            SocketAddr::V6(_) => panic!("IPv4 expected"),
        }
    }

    fn bytes(start: u8) -> [u8; 32] {
        std::array::from_fn(|index| start.wrapping_add(index as u8))
    }

    fn resign(encoded: &mut [u8], capability: &Capability, direction: Direction) {
        let tag_start = encoded.len() - TAG_LEN;
        let tag = sign(
            &encoded[4..tag_start],
            key_for_direction(capability, direction),
        );
        encoded[tag_start..].copy_from_slice(&tag);
    }

    fn test_settings() -> Settings {
        Settings {
            max_open_connections: 8,
            connect_timeout: Duration::from_millis(200),
            io_timeout: Duration::from_millis(200),
            reservation_timeout: Duration::from_secs(1),
        }
    }

    fn short_settings() -> Settings {
        Settings {
            max_open_connections: 8,
            connect_timeout: Duration::from_millis(100),
            io_timeout: SHORT,
            reservation_timeout: SHORT,
        }
    }

    fn test_minter(capability: Capability, admission: Admission) -> Minter {
        Minter {
            capability,
            admission,
            settings: test_settings(),
        }
    }

    fn test_joiner(capability: Capability) -> Joiner {
        test_joiner_with_settings(capability, test_settings())
    }

    fn test_joiner_with_settings(capability: Capability, settings: Settings) -> Joiner {
        Joiner {
            capability,
            settings,
        }
    }

    async fn write_raw<S: AsyncWrite + Unpin>(stream: &mut S, encoded: &[u8]) {
        stream.write_all(encoded).await.unwrap();
    }

    async fn read_raw<S: AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
        read_encoded_frame(stream, Duration::from_millis(200))
            .await
            .unwrap()
    }

    fn hex(value: &str) -> Vec<u8> {
        value
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let pair = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(pair, 16).unwrap()
            })
            .collect()
    }

    #[test]
    fn a_replacement_takes_the_seat_without_ever_leaving_it_vacant() {
        let admission = Admission::new();
        let now = Instant::now();
        let lost = admission
            .reserve(now, Duration::from_secs(10))
            .unwrap()
            .commit(now)
            .unwrap();

        let replacement = Reservation::replacing(&lost, now, Duration::from_secs(10)).unwrap();
        drop(lost);

        assert!(matches!(
            admission.reserve(now, Duration::from_secs(10)),
            Err(Refusal::Busy)
        ));
        let occupancy = replacement.commit(now).unwrap();
        assert_eq!(admission.status(now), AdmissionStatus::Occupied);
        assert!(Reservation::replacing(&occupancy, now, Duration::ZERO).is_ok());
        assert_eq!(admission.status(now), AdmissionStatus::Vacant);
    }
}
