use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Instant;

use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use str0m::net::{Protocol, Transmit};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Instant as TokioInstant, sleep_until};

use crate::audio::brir::Brirs;
use crate::audio::playback::{PlayoutProducer, ResetControl};
use crate::net::peer_audio::{InboundInput, InboundRenderer};
use crate::tuning::MIN_RING_CAPACITY;

use super::Role;
use super::engine::{DatagramErrorClass, Engine, EngineEvent};
use super::sdp::{ValidatedAnswer, ValidatedOffer};

const COMMAND_SAMPLE_CHUNK: usize = 2048;
const EVENT_RING_CAPACITY: usize = 64;
const RECEIVE_BUFFER_LEN: usize = 64 * 1024;

type AttemptId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum ConnectionState {
    Waiting = 0,
    SecureReady = 1,
    Closed = 2,
    Failed = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum WorkerErrorCategory {
    Configuration = 1,
    Signalling = 2,
    Routing = 3,
    Protocol = 4,
    Engine = 5,
    Io = 6,
    Panic = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkerError {
    pub(super) category: WorkerErrorCategory,
    pub(super) message: &'static str,
}

impl fmt::Display for WorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for WorkerError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkerEvent {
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

pub(super) struct WorkerInput {
    pub(super) role: Role,
    pub(super) local_address: SocketAddr,
    pub(super) capture_rate: u32,
    pub(super) output_rate: u32,
    pub(super) brirs: Brirs,
    pub(super) playout: PlayoutProducer,
    pub(super) reset: ResetControl,
    pub(super) playout_overflows: Arc<AtomicU64>,
}

struct PublishedState {
    attempt_id: AtomicU64,
    connection: AtomicU8,
    local_muted: AtomicBool,
    peer_muted: AtomicBool,
    gaps: AtomicU64,
    error: AtomicU8,
    local_seat: u8,
    peer_seat: u8,
}

impl PublishedState {
    fn new(role: Role) -> Self {
        Self {
            attempt_id: AtomicU64::new(0),
            connection: AtomicU8::new(ConnectionState::Waiting as u8),
            local_muted: AtomicBool::new(false),
            peer_muted: AtomicBool::new(false),
            gaps: AtomicU64::new(0),
            error: AtomicU8::new(0),
            local_seat: role.local_seat(),
            peer_seat: role.expected_peer_seat(),
        }
    }

    fn connection(&self) -> ConnectionState {
        match self.connection.load(Ordering::Acquire) {
            1 => ConnectionState::SecureReady,
            2 => ConnectionState::Closed,
            3 => ConnectionState::Failed,
            _ => ConnectionState::Waiting,
        }
    }

    fn attempt_id(&self) -> AttemptId {
        self.attempt_id.load(Ordering::Acquire)
    }

    fn reset_attempt(&self, attempt_id: AttemptId) {
        self.local_muted.store(false, Ordering::Release);
        self.peer_muted.store(false, Ordering::Release);
        self.gaps.store(0, Ordering::Release);
        self.error.store(0, Ordering::Release);
        self.attempt_id.store(attempt_id, Ordering::Release);
        self.connection
            .store(ConnectionState::Waiting as u8, Ordering::Release);
    }

    fn fail(&self, error: WorkerError) {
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
            _ => return None,
        };
        Some(error(category))
    }
}

pub(super) struct Handle {
    capture: HeapProd<f32>,
    commands: UnboundedSender<Command>,
    events: HeapCons<WorkerEvent>,
    state: Arc<PublishedState>,
    outbound_overflows: Arc<AtomicU64>,
    playout_overflows: Arc<AtomicU64>,
    local_address: SocketAddr,
    capture_finished: bool,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    pub(super) fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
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
            self.send(Command::CaptureReady(pushed))?;
        }
        Ok(())
    }

    pub(super) fn set_muted(&self, muted: bool) -> Result<(), WorkerError> {
        self.send(Command::SetMuted(muted))
    }

    pub(super) fn finish(&mut self) -> Result<(), WorkerError> {
        if !self.capture_finished {
            self.send(Command::Finish)?;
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

    pub(super) fn local_seat(&self) -> u8 {
        self.state.local_seat
    }

    pub(super) fn peer_seat(&self) -> u8 {
        self.state.peer_seat
    }

    pub(super) fn muted(&self) -> bool {
        self.state.local_muted.load(Ordering::Acquire)
    }

    pub(super) fn peer_muted(&self) -> bool {
        self.state.peer_muted.load(Ordering::Acquire)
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

    pub(super) fn worker_error(&self) -> Option<WorkerError> {
        self.state.error()
    }

    pub(super) fn local_address(&self) -> SocketAddr {
        self.local_address
    }

    pub(super) fn drain_events(&mut self) -> Vec<WorkerEvent> {
        std::iter::from_fn(|| self.events.try_pop()).collect()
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
        self.request_attempt_value(|attempt_id, reply| Command::AcceptAnswer {
            attempt_id,
            answer,
            reply,
        })
    }

    #[cfg(test)]
    fn barrier(&self) -> Result<(), WorkerError> {
        self.request_value(Command::Barrier)
    }

    #[cfg(test)]
    fn send_raw(&self, contents: Vec<u8>) -> Result<(), WorkerError> {
        self.request_value(|reply| Command::SendRaw { contents, reply })
    }

    fn shutdown_inner(&mut self) -> Result<(), WorkerError> {
        let Some(thread) = self.thread.take() else {
            return self.state.error().map_or(Ok(()), Err);
        };
        let attempt_error = self.state.error();
        let command_result = if self.state.connection() == ConnectionState::Closed {
            Ok(())
        } else {
            self.request(Command::Shutdown)
                .and_then(receive_reply)
                .and_then(|result| result)
        };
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

enum Command {
    CaptureReady(usize),
    SetMuted(bool),
    Finish,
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
        reply: SyncSender<AttemptReply<()>>,
    },
    ReplaceAttempt(SyncSender<Result<(), WorkerError>>),
    #[cfg(test)]
    Barrier(SyncSender<Result<(), WorkerError>>),
    #[cfg(test)]
    SendRaw {
        contents: Vec<u8>,
        reply: SyncSender<Result<(), WorkerError>>,
    },
    Shutdown(SyncSender<Result<(), WorkerError>>),
}

pub(super) fn start(input: WorkerInput) -> Result<Handle, WorkerError> {
    start_inner(input, None)
}

#[cfg(test)]
fn start_traced(input: WorkerInput, trace: Trace) -> Result<Handle, WorkerError> {
    start_inner(input, Some(trace))
}

fn start_inner(
    input: WorkerInput,
    #[cfg(test)] trace: Option<Trace>,
    #[cfg(not(test))] _trace: Option<()>,
) -> Result<Handle, WorkerError> {
    validate_local_address(input.local_address)?;
    let role = input.role;
    let playout_overflows = input.playout_overflows.clone();
    let state = Arc::new(PublishedState::new(role));
    let outbound_overflows = Arc::new(AtomicU64::new(0));
    let (capture_producer, capture_consumer) = HeapRb::<f32>::new(MIN_RING_CAPACITY).split();
    let (event_producer, event_consumer) = HeapRb::<WorkerEvent>::new(EVENT_RING_CAPACITY).split();
    let (command_sender, command_receiver) = unbounded_channel();
    let (startup_sender, startup_receiver) = sync_channel(1);
    let panic_state = state.clone();
    let thread_state = state.clone();

    let thread = std::thread::Builder::new()
        .name("resonance-direct".to_owned())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                run_thread(
                    input,
                    capture_consumer,
                    command_receiver,
                    event_producer,
                    thread_state,
                    startup_sender,
                    #[cfg(test)]
                    trace,
                )
            }));
            if result.is_err() {
                panic_state.fail(error(WorkerErrorCategory::Panic));
            }
        })
        .map_err(|_| error(WorkerErrorCategory::Configuration))?;

    let local_address = match startup_receiver.recv() {
        Ok(Ok(address)) => address,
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
    };

    Ok(Handle {
        capture: capture_producer,
        commands: command_sender,
        events: event_consumer,
        state,
        outbound_overflows,
        playout_overflows,
        local_address,
        capture_finished: false,
        thread: Some(thread),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_thread(
    input: WorkerInput,
    capture: HeapCons<f32>,
    commands: UnboundedReceiver<Command>,
    events: HeapProd<WorkerEvent>,
    state: Arc<PublishedState>,
    startup: SyncSender<Result<SocketAddr, WorkerError>>,
    #[cfg(test)] trace: Option<Trace>,
) {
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
            return;
        }
    };

    runtime.block_on(async move {
        let mut core = match Core::new(
            input,
            capture,
            commands,
            events,
            state.clone(),
            #[cfg(test)]
            trace,
        )
        .await
        {
            Ok(core) => core,
            Err(startup_error) => {
                state.fail(startup_error);
                let _ = startup.send(Err(startup_error));
                return;
            }
        };
        if startup.send(Ok(core.local_address)).is_err() {
            let _ = core.close().await;
            return;
        }
        if let Err(worker_error) = core.run().await {
            core.publish_failure(worker_error);
            let _ = core.close().await;
        }
    });
}

struct Core {
    socket: UdpSocket,
    local_address: SocketAddr,
    expected_remote: Option<SocketAddr>,
    attempt_id: AttemptId,
    role: Role,
    capture_rate: u32,
    capture: HeapCons<f32>,
    commands: UnboundedReceiver<Command>,
    events: HeapProd<WorkerEvent>,
    state: Arc<PublishedState>,
    engine: Option<Engine>,
    closing: bool,
    #[cfg(test)]
    trace: Option<Trace>,
}

impl Core {
    async fn new(
        input: WorkerInput,
        capture: HeapCons<f32>,
        commands: UnboundedReceiver<Command>,
        events: HeapProd<WorkerEvent>,
        state: Arc<PublishedState>,
        #[cfg(test)] trace: Option<Trace>,
    ) -> Result<Self, WorkerError> {
        let socket = UdpSocket::bind(input.local_address)
            .await
            .map_err(|_| error(WorkerErrorCategory::Configuration))?;
        let local_address = socket
            .local_addr()
            .map_err(|_| error(WorkerErrorCategory::Configuration))?;
        let inbound = InboundRenderer::new(InboundInput {
            output_rate: input.output_rate,
            brirs: input.brirs,
            playout: input.playout,
            reset: input.reset,
            overflows: input.playout_overflows,
        });
        let engine = Engine::new(Instant::now(), input.role, input.capture_rate, inbound)
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        let mut core = Self {
            socket,
            local_address,
            expected_remote: None,
            attempt_id: 0,
            role: input.role,
            capture_rate: input.capture_rate,
            capture,
            commands,
            events,
            state,
            engine: Some(engine),
            closing: false,
            #[cfg(test)]
            trace,
        };
        core.flush_engine().await?;
        let added = core
            .engine_mut()?
            .add_local_candidate(local_address)
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        core.flush_engine().await?;
        if !added {
            return Err(error(WorkerErrorCategory::Configuration));
        }
        Ok(core)
    }

    async fn run(&mut self) -> Result<(), WorkerError> {
        let mut receive_buffer = vec![0; RECEIVE_BUFFER_LEN];
        loop {
            let wake = if self.state.connection() == ConnectionState::Failed {
                tokio::select! {
                    command = self.commands.recv() => Wake::Command(command),
                    received = self.socket.recv_from(&mut receive_buffer) => Wake::Datagram(received),
                }
            } else {
                let deadline = self.engine_ref()?.next_timeout();
                if deadline <= Instant::now() {
                    let timeout_result = self.handle_timeout().await;
                    if !self.apply_attempt_result(timeout_result)? {
                        return Ok(());
                    }
                    continue;
                }
                tokio::select! {
                    command = self.commands.recv() => Wake::Command(command),
                    received = self.socket.recv_from(&mut receive_buffer) => Wake::Datagram(received),
                    _ = sleep_until(TokioInstant::from_std(deadline)) => Wake::Timeout,
                }
            };

            let result = match wake {
                Wake::Command(Some(command)) => self.handle_command(command).await,
                Wake::Command(None) => {
                    self.close().await?;
                    return Ok(());
                }
                Wake::Datagram(Ok((len, source))) => {
                    if self.state.connection() == ConnectionState::Failed {
                        Ok(true)
                    } else {
                        self.handle_datagram(source, &receive_buffer[..len]).await
                    }
                }
                Wake::Datagram(Err(_)) => return Err(error(WorkerErrorCategory::Io)),
                Wake::Timeout => self.handle_timeout().await,
            };
            if !self.apply_attempt_result(result)? {
                return Ok(());
            }
        }
    }

    fn apply_attempt_result(
        &mut self,
        result: Result<bool, WorkerError>,
    ) -> Result<bool, WorkerError> {
        match result {
            Ok(keep_running) => Ok(keep_running),
            Err(worker_error) if worker_error.category == WorkerErrorCategory::Io => {
                Err(worker_error)
            }
            Err(worker_error) => {
                self.publish_failure(worker_error);
                Ok(true)
            }
        }
    }

    async fn handle_command(&mut self, command: Command) -> Result<bool, WorkerError> {
        if self.state.connection() == ConnectionState::Failed {
            return self.handle_failed_command(command).await;
        }
        match command {
            Command::CaptureReady(count) => {
                self.engine_mut()?.advance_now(Instant::now());
                self.consume_capture(count)?;
                self.flush_engine().await
            }
            Command::SetMuted(muted) => {
                let engine = self.engine_mut()?;
                engine.advance_now(Instant::now());
                engine
                    .set_muted(muted)
                    .map_err(|_| error(WorkerErrorCategory::Engine))?;
                self.state.local_muted.store(muted, Ordering::Release);
                self.flush_engine().await
            }
            Command::Finish => {
                let engine = self.engine_mut()?;
                engine.advance_now(Instant::now());
                engine
                    .finish()
                    .map_err(|_| error(WorkerErrorCategory::Engine))?;
                self.flush_engine().await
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
                        let remote = sole_candidate(validated.candidate_addresses())?;
                        self.expected_remote = Some(remote);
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
                reply,
            } => {
                if !self.current_attempt(attempt_id, &reply) {
                    return Ok(true);
                }
                let mut result = ValidatedAnswer::parse(&answer)
                    .map_err(|_| error(WorkerErrorCategory::Signalling))
                    .and_then(|validated| {
                        let remote = sole_candidate(validated.candidate_addresses())?;
                        self.expected_remote = Some(remote);
                        self.engine_mut()?
                            .accept_answer(validated)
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
            Command::ReplaceAttempt(reply) => {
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
            Command::Shutdown(reply) => {
                let result = self.close().await;
                let _ = reply.send(result);
                Ok(false)
            }
        }
    }

    async fn handle_failed_command(&mut self, command: Command) -> Result<bool, WorkerError> {
        let attempt_error = self
            .state
            .error()
            .unwrap_or_else(|| error(WorkerErrorCategory::Engine));
        match command {
            Command::CaptureReady(count) => {
                self.discard_capture(count);
                Ok(true)
            }
            Command::SetMuted(_) | Command::Finish => Ok(true),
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
            Command::ReplaceAttempt(reply) => {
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
            Command::Shutdown(reply) => {
                let result = self.close().await;
                let _ = reply.send(result);
                Ok(false)
            }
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
            self.engine_mut()?
                .push_samples(&samples[..popped])
                .map_err(|_| error(WorkerErrorCategory::Engine))?;
            remaining -= popped;
        }
        Ok(())
    }

    async fn handle_datagram(
        &mut self,
        source: SocketAddr,
        contents: &[u8],
    ) -> Result<bool, WorkerError> {
        if self.expected_remote != Some(source) {
            return Ok(true);
        }
        #[cfg(test)]
        self.record(RouteTrace::Receive {
            protocol: Protocol::Udp,
            source,
            destination: self.local_address,
        });
        let local_address = self.local_address;
        match self
            .engine_mut()?
            .handle_datagram(Instant::now(), source, local_address, contents)
        {
            Ok(()) => self.flush_engine().await,
            Err(engine_error)
                if engine_error.classify_datagram() == DatagramErrorClass::Discard =>
            {
                self.flush_engine().await
            }
            Err(_) => match self.flush_engine().await {
                Err(worker_error) if worker_error.category == WorkerErrorCategory::Io => {
                    Err(worker_error)
                }
                _ => Err(error(WorkerErrorCategory::Engine)),
            },
        }
    }

    #[cfg(test)]
    async fn send_raw(&self, contents: &[u8]) -> Result<(), WorkerError> {
        let destination = self
            .expected_remote
            .ok_or_else(|| error(WorkerErrorCategory::Routing))?;
        let sent = self
            .socket
            .send_to(contents, destination)
            .await
            .map_err(|_| error(WorkerErrorCategory::Io))?;
        if sent != contents.len() {
            return Err(error(WorkerErrorCategory::Io));
        }
        Ok(())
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
        for transmit in transmits {
            validate_transmit(&transmit, self.local_address, self.expected_remote)?;
            let sent = self
                .socket
                .send_to(&transmit.contents, transmit.destination)
                .await
                .map_err(|_| error(WorkerErrorCategory::Io))?;
            if sent != transmit.contents.len() {
                return Err(error(WorkerErrorCategory::Io));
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
        self.publish_engine_events()
    }

    fn publish_engine_events(&mut self) -> Result<bool, WorkerError> {
        for event in self.engine_mut()?.take_events() {
            match event {
                EngineEvent::DtlsConnected { .. } => {}
                EngineEvent::SecureReady {
                    local_seat,
                    peer_seat,
                    peer_muted,
                } => {
                    if local_seat != self.state.local_seat || peer_seat != self.state.peer_seat {
                        return Err(error(WorkerErrorCategory::Protocol));
                    }
                    self.state.peer_muted.store(peer_muted, Ordering::Release);
                    self.state
                        .connection
                        .store(ConnectionState::SecureReady as u8, Ordering::Release);
                    self.publish(WorkerEvent::SecureReady {
                        attempt_id: self.attempt_id,
                        local_seat,
                        peer_seat,
                        peer_muted,
                    });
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
                EngineEvent::Closed => return Err(error(WorkerErrorCategory::Engine)),
            }
        }
        Ok(true)
    }

    async fn replace_attempt(&mut self) -> Result<(), WorkerError> {
        let mut old = self
            .engine
            .take()
            .ok_or_else(|| error(WorkerErrorCategory::Engine))?;
        let _ = old.close();
        let old_remote = self.expected_remote.take();
        if old_remote.is_some() {
            for transmit in old.take_transmits() {
                validate_transmit(&transmit, self.local_address, old_remote)?;
                let sent = self
                    .socket
                    .send_to(&transmit.contents, transmit.destination)
                    .await
                    .map_err(|_| error(WorkerErrorCategory::Io))?;
                if sent != transmit.contents.len() {
                    return Err(error(WorkerErrorCategory::Io));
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
        } else {
            old.take_transmits();
        }
        let inbound = old.into_inbound();
        while self.capture.try_pop().is_some() {}
        self.attempt_id = self
            .attempt_id
            .checked_add(1)
            .ok_or_else(|| error(WorkerErrorCategory::Configuration))?;
        self.state.reset_attempt(self.attempt_id);
        self.publish(WorkerEvent::Waiting {
            attempt_id: self.attempt_id,
        });
        let mut fresh = Engine::new(Instant::now(), self.role, self.capture_rate, inbound)
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        if !fresh
            .add_local_candidate(self.local_address)
            .map_err(|_| error(WorkerErrorCategory::Engine))?
        {
            return Err(error(WorkerErrorCategory::Configuration));
        }
        self.engine = Some(fresh);
        self.flush_engine().await?;
        Ok(())
    }

    async fn close(&mut self) -> Result<(), WorkerError> {
        self.closing = true;
        let Some(engine) = self.engine.as_mut() else {
            self.publish_closed();
            return Ok(());
        };
        engine
            .close()
            .map_err(|_| error(WorkerErrorCategory::Engine))?;
        if self.expected_remote.is_some() {
            let _ = self.flush_engine().await?;
        } else {
            self.engine_mut()?.take_transmits();
            let _ = self.publish_engine_events()?;
        }
        self.publish_closed();
        Ok(())
    }

    fn publish_failure(&mut self, worker_error: WorkerError) {
        self.state.fail(worker_error);
        self.publish(WorkerEvent::Failed {
            attempt_id: self.attempt_id,
            error: worker_error,
        });
    }

    fn publish_closed(&mut self) {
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

    fn engine_ref(&self) -> Result<&Engine, WorkerError> {
        self.engine
            .as_ref()
            .ok_or_else(|| error(WorkerErrorCategory::Engine))
    }

    fn engine_mut(&mut self) -> Result<&mut Engine, WorkerError> {
        self.engine
            .as_mut()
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
    Datagram(std::io::Result<(usize, SocketAddr)>),
    Timeout,
}

fn validate_local_address(address: SocketAddr) -> Result<(), WorkerError> {
    match address.ip() {
        IpAddr::V4(ip) if ip.is_loopback() => Ok(()),
        _ => Err(error(WorkerErrorCategory::Configuration)),
    }
}

fn sole_candidate(candidates: &[SocketAddr]) -> Result<SocketAddr, WorkerError> {
    match candidates {
        [address] => Ok(*address),
        _ => Err(error(WorkerErrorCategory::Routing)),
    }
}

fn validate_transmit(
    transmit: &Transmit,
    local_address: SocketAddr,
    expected_remote: Option<SocketAddr>,
) -> Result<(), WorkerError> {
    if transmit.proto != Protocol::Udp {
        return Err(error(WorkerErrorCategory::Protocol));
    }
    if transmit.source != local_address || expected_remote != Some(transmit.destination) {
        return Err(error(WorkerErrorCategory::Routing));
    }
    Ok(())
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
    };
    WorkerError { category, message }
}

#[cfg(test)]
#[derive(Clone, Default)]
struct Trace(Arc<std::sync::Mutex<Vec<RouteTrace>>>);

#[cfg(test)]
impl Trace {
    fn record(&self, entry: RouteTrace) {
        self.0.lock().unwrap().push(entry);
    }

    fn entries(&self) -> Vec<RouteTrace> {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
enum RouteTrace {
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
    use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket as StdUdpSocket};
    use std::thread;
    use std::time::Duration;

    use ringbuf::traits::{Observer, Split};
    use str0m::net::DatagramSend;

    use crate::audio::codec::Decoder;
    use crate::audio::convolve::Convolver;
    use crate::audio::playback::{Renderer, crossfade_frames, live_core};
    use crate::net::peer_audio::OutboundSender;
    use crate::seat::Direction;
    use crate::tuning::{CONVOLVE_PARTITION_LEN, DRY_LANE_SCALE};

    use super::*;

    const DEADLINE: Duration = Duration::from_secs(3);

    struct Fixture {
        handle: Handle,
        playout: Option<HeapCons<[f32; 5]>>,
        renderer: Option<Renderer>,
        trace: Trace,
    }

    fn spawn_worker(role: Role) -> Fixture {
        spawn_worker_with_live_renderer(role, false)
    }

    fn spawn_worker_with_live_renderer(role: Role, retain_renderer: bool) -> Fixture {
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
        let handle = start_traced(
            WorkerInput {
                role,
                local_address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into(),
                capture_rate: 48_000,
                output_rate: 48_000,
                brirs: Brirs::prepare(48_000).unwrap(),
                playout,
                reset,
                playout_overflows,
            },
            trace.clone(),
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

    #[test]
    fn two_isolated_workers_negotiate_validated_sdp_and_publish_fixed_seats() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);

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
                    let _ = joiner_commands.send(Command::Finish);
                    let _ = minter_commands.send(Command::Finish);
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
    fn reference_pcm_crosses_real_udp_srtp_into_ahead_lanes() {
        let mut joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        joiner.handle.push_samples(&pcm_frame(99)).unwrap();
        joiner.handle.barrier().unwrap();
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

        joiner.handle.replace_attempt().unwrap();
        let minter = spawn_worker(Role::Minter);
        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);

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
    fn validated_sdp_with_multiple_routes_fails_the_attempt_boundedly() {
        let joiner = spawn_worker(Role::Joiner);
        let mut minter = spawn_worker(Role::Minter);
        let offer = add_second_candidate(&joiner.handle.create_offer().unwrap());

        let route_error = minter.handle.accept_offer(offer).unwrap_err();
        assert_eq!(route_error.category, WorkerErrorCategory::Routing);
        assert!(route_error.message.len() < 64);
        wait_for(|| minter.handle.connection() == ConnectionState::Failed);
        minter.handle.replace_attempt().unwrap();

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
            validate_transmit(&wrong_protocol, local, Some(remote))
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
            validate_transmit(&wrong_source, local, Some(remote))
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
            validate_transmit(&wrong_destination, local, Some(remote))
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
    fn replacing_both_attempts_drops_stale_media_control_and_capture_state() {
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
        assert!(!minter.handle.muted());
        assert!(!minter.handle.peer_muted());
        assert_eq!(joiner.handle.gaps(), 0);
        let mut stale_output = [1.0; 960];
        minter.renderer.as_mut().unwrap().render(&mut stale_output);
        assert_eq!(stale_output, [0.0; 960]);

        negotiate(&joiner.handle, &minter.handle);
        wait_ready(&joiner.handle, &minter.handle);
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
        let started = Instant::now();

        joiner.handle.shutdown().unwrap();

        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(trace.entries().iter().any(|entry| matches!(
            entry,
            RouteTrace::Transmit {
                close_notify: true,
                ..
            }
        )));
        let _ = minter.handle.shutdown();
        assert!(started.elapsed() < Duration::from_millis(750));
    }
}
