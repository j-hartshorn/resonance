use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use tokio::time::interval;

use crate::headless::events::EventWriter;
use crate::headless::sink::{Sink, SinkError};
use crate::headless::source::Source;
use crate::net::direct::{
    Cleanup, ConnectionState, Diagnosed, DirectCounters, DirectError, DirectHandle, FileError,
    MintedCapability, PreparedMinter, ReplyCode, ReplyError, WorkerError, WorkerEvent, read_reply,
};
use crate::tuning::PLAYOUT_RING_MS;

const TICK: Duration = Duration::from_millis(10);
const REPLY_POLL: Duration = Duration::from_millis(100);
const DRAIN: Duration = Duration::from_millis(PLAYOUT_RING_MS);

#[derive(Debug)]
pub(crate) enum HeadlessDirectError {
    Publish(FileError),
    Activate(DirectError),
    Cleanup(FileError),
    Events(io::Error),
    Sink(SinkError),
    Worker(WorkerError),
}

impl HeadlessDirectError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Publish(error) => format!("Could not publish the direct link: {error}."),
            Self::Activate(error) => format!("Could not activate the direct link: {error}."),
            Self::Cleanup(error) => format!("Could not clean up the direct link: {error}."),
            Self::Events(error) => format!("Could not write the event log: {error}."),
            Self::Sink(error) => error.message(),
            Self::Worker(error) => format!("Direct session failed: {error}."),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_minter<W: io::Write>(
    start: Instant,
    prepared: PreparedMinter,
    minted: MintedCapability,
    link_path: PathBuf,
    reply_path: Option<PathBuf>,
    source: Source,
    sink: Sink,
    mut events: Option<EventWriter<W>>,
    underruns: Arc<AtomicU64>,
) -> Result<(), HeadlessDirectError> {
    let (handle, published) = match publish_and_activate(prepared, minted, &link_path, &mut events)
    {
        Ok(active) => active,
        Err(error) => {
            let _ = sink.close();
            return Err(error);
        }
    };
    let replies = reply_path.map(ReplyInbox::new);
    let result = run(start, handle, replies, source, sink, events, underruns).await;
    let cleanup = published.cleanup();
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(error)) => Err(HeadlessDirectError::Cleanup(error)),
    }
}

pub(crate) async fn run_joiner<W: io::Write>(
    start: Instant,
    handle: DirectHandle,
    reply: Option<(ReplyCode, PathBuf)>,
    source: Source,
    sink: Sink,
    events: Option<EventWriter<W>>,
    underruns: Arc<AtomicU64>,
) -> Result<(), HeadlessDirectError> {
    if let Some((code, path)) = &reply
        && let Err(error) = code.replace_file(path)
    {
        let _ = sink.close();
        return Err(HeadlessDirectError::Publish(error));
    }
    let result = run(start, handle, None, source, sink, events, underruns).await;
    if let Some((code, path)) = &reply {
        let _ = code.cleanup_file(path);
    }
    result
}

struct ReplyInbox {
    path: PathBuf,
    next_poll: Instant,
    handled: Option<(String, SystemTime)>,
}

impl ReplyInbox {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            next_poll: Instant::now(),
            handled: None,
        }
    }

    fn poll(&mut self, now: Instant, accept: impl FnOnce(&str) -> Result<(), ReplyError>) {
        if now < self.next_poll {
            return;
        }
        self.next_poll = now + REPLY_POLL;
        let Some(submission) =
            read_reply(&self.path).filter(|submission| self.handled.as_ref() != Some(submission))
        else {
            return;
        };
        let _ = accept(&submission.0);
        self.handled = Some(submission);
    }
}

fn publish_and_activate<W: io::Write>(
    mut prepared: PreparedMinter,
    minted: MintedCapability,
    link_path: &Path,
    events: &mut Option<EventWriter<W>>,
) -> Result<(DirectHandle, PublishedLink), HeadlessDirectError> {
    let diagnostics = prepared.drain_diagnostics();
    if let Some(events) = events.as_mut() {
        events
            .diagnostics(&diagnostics)
            .and_then(|()| events.flush())
            .map_err(HeadlessDirectError::Events)?;
    }
    minted
        .replace_file(link_path)
        .map_err(HeadlessDirectError::Publish)?;
    let published = PublishedLink {
        minted,
        path: link_path.to_path_buf(),
        cleanup: true,
    };
    if let Some(events) = events.as_mut()
        && let Err(error) = events
            .link_minted(Instant::now())
            .and_then(|()| events.flush())
    {
        return Err(cleanup_after_failure(
            published,
            HeadlessDirectError::Events(error),
        ));
    }
    let handle = match prepared.activate_one_session() {
        Ok(handle) => handle,
        Err(error) => {
            return Err(cleanup_after_failure(
                published,
                HeadlessDirectError::Activate(error),
            ));
        }
    };
    Ok((handle, published))
}

fn cleanup_after_failure(
    published: PublishedLink,
    primary: HeadlessDirectError,
) -> HeadlessDirectError {
    let _ = published.cleanup();
    primary
}

struct PublishedLink {
    minted: MintedCapability,
    path: PathBuf,
    cleanup: bool,
}

impl PublishedLink {
    fn cleanup(mut self) -> Result<(), FileError> {
        match self.minted.cleanup_file(&self.path)? {
            Cleanup::Removed | Cleanup::Missing | Cleanup::NotOwned => {
                self.cleanup = false;
                Ok(())
            }
        }
    }
}

impl Drop for PublishedLink {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = self.minted.cleanup_file(&self.path);
        }
    }
}

#[derive(Default)]
struct FileSourceEnqueue {
    samples: Vec<f32>,
    accepted: usize,
}

impl FileSourceEnqueue {
    fn is_empty(&self) -> bool {
        self.accepted == self.samples.len()
    }

    fn add_due(&mut self, due: &[f32]) {
        debug_assert!(self.is_empty());
        self.samples.clear();
        self.samples.extend_from_slice(due);
        self.accepted = 0;
    }

    fn retry<E>(
        &mut self,
        source_finished: bool,
        enqueue: impl FnOnce(&[f32]) -> Result<usize, E>,
    ) -> Result<bool, E> {
        if !self.is_empty() {
            self.accepted += enqueue(&self.samples[self.accepted..])?;
            if self.is_empty() {
                self.samples.clear();
                self.accepted = 0;
            }
        }
        Ok(source_finished && self.is_empty())
    }

    #[cfg(test)]
    fn step<E>(
        &mut self,
        due: &[f32],
        source_finished: bool,
        enqueue: impl FnOnce(&[f32]) -> Result<usize, E>,
    ) -> Result<bool, E> {
        if self.is_empty() {
            self.add_due(due);
        }
        self.retry(source_finished, enqueue)
    }
}

async fn run<W: io::Write>(
    start: Instant,
    mut handle: DirectHandle,
    mut replies: Option<ReplyInbox>,
    mut source: Source,
    mut sink: Sink,
    mut events: Option<EventWriter<W>>,
    underruns: Arc<AtomicU64>,
) -> Result<(), HeadlessDirectError> {
    let mut lifecycle = Lifecycle::new(start);
    let mut pending_source = FileSourceEnqueue::default();
    let mut ticker = interval(TICK);
    loop {
        ticker.tick().await;
        let now = Instant::now();
        if let Some(replies) = replies.as_mut().filter(|_| !lifecycle.draining()) {
            replies.poll(now, |code| handle.accept_reply(code).map(|_| ()));
        }
        let diagnostics = handle.drain_diagnostics();
        if let Some(writer) = events.as_mut()
            && let Err(error) = writer.diagnostics(&diagnostics)
        {
            return finish(
                Err(HeadlessDirectError::Events(error)),
                handle,
                sink,
                events,
            );
        }
        let worker_events = handle.drain_events();
        let step = lifecycle.observe(
            now,
            &worker_events,
            handle.connection(),
            handle.attempt_id(),
            handle.local_seat(),
            handle.peer_muted(),
            handle.worker_error(),
        );

        match apply_step(
            now,
            &step,
            lifecycle.draining(),
            || handle.stop_signalling(),
            events.as_mut(),
        ) {
            Ok(TickAction::Continue) => {}
            Ok(TickAction::Fail(error)) => {
                return finish(
                    Err(HeadlessDirectError::Worker(error)),
                    handle,
                    sink,
                    events,
                );
            }
            Err(error) => {
                return finish(
                    Err(HeadlessDirectError::Events(error)),
                    handle,
                    sink,
                    events,
                );
            }
        }

        if let Some(elapsed) = lifecycle.pacing_elapsed(now) {
            if pending_source.is_empty() {
                pending_source.add_due(source.due(elapsed));
            }
            let source_finished = source.finished();
            let ready_to_finish = match pending_source.retry(source_finished, |samples| {
                handle.push_samples_lossless(samples)
            }) {
                Ok(ready) => ready,
                Err(error) => {
                    return finish(
                        Err(HeadlessDirectError::Worker(error)),
                        handle,
                        sink,
                        events,
                    );
                }
            };
            if ready_to_finish && lifecycle.begin_local_eof(now) {
                if let Err(error) = handle.stop_signalling() {
                    return finish(
                        Err(HeadlessDirectError::Worker(error)),
                        handle,
                        sink,
                        events,
                    );
                }
                if let Err(error) = handle.finish() {
                    return finish(
                        Err(HeadlessDirectError::Worker(error)),
                        handle,
                        sink,
                        events,
                    );
                }
            }
        }

        if let Err(error) = sink.run_to(now) {
            return finish(Err(HeadlessDirectError::Sink(error)), handle, sink, events);
        }

        if step.stats_due
            && let Some(writer) = events.as_mut()
            && let Err(error) = write_stats(writer, now, &underruns, &handle)
        {
            return finish(
                Err(HeadlessDirectError::Events(error)),
                handle,
                sink,
                events,
            );
        }

        if lifecycle.drain_complete(now) {
            return finish(Ok(()), handle, sink, events);
        }
    }
}

fn write_stats<W: io::Write>(
    writer: &mut EventWriter<W>,
    now: Instant,
    underruns: &AtomicU64,
    handle: &DirectHandle,
) -> io::Result<()> {
    writer.stats(
        now,
        DirectCounters {
            underruns: underruns.load(Ordering::Relaxed),
            outbound_overflows: handle.outbound_overflows(),
            playout_overflows: handle.playout_overflows(),
            receive_errors: handle.receive_errors(),
            send_failures: handle.send_failures(),
            concealed: handle.concealed(),
            playout_delay_ms: handle.playout_delay_ms(),
        },
    )?;
    writer.flush()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TickAction {
    Continue,
    Fail(WorkerError),
}

fn apply_step<W: io::Write>(
    now: Instant,
    step: &Step,
    draining: bool,
    stop_signalling: impl FnOnce() -> Result<(), WorkerError>,
    events: Option<&mut EventWriter<W>>,
) -> io::Result<TickAction> {
    let signalling = if draining || step.failure.is_some() {
        stop_signalling()
    } else {
        Ok(())
    };
    if let Some(writer) = events {
        for event in &step.log {
            match *event {
                LogEvent::SeatAssigned(seat) => writer.seat_assigned(now, seat)?,
                LogEvent::Connected => writer.peer_connected(now)?,
                LogEvent::Lost => writer.peer_lost(now)?,
                LogEvent::Muted(muted) => writer.peer_muted(now, muted)?,
            }
        }
        if step.log.contains(&LogEvent::Connected) {
            writer.flush()?;
        }
    }
    Ok(match step.failure.or(signalling.err()) {
        Some(error) => TickAction::Fail(error),
        None => TickAction::Continue,
    })
}

fn finish<W: io::Write>(
    outcome: Result<(), HeadlessDirectError>,
    mut handle: DirectHandle,
    sink: Sink,
    mut events: Option<EventWriter<W>>,
) -> Result<(), HeadlessDirectError> {
    let signalling_result = handle
        .stop_signalling()
        .map_err(HeadlessDirectError::Worker);
    let Diagnosed {
        value: worker_result,
        diagnostics,
    } = handle.shutdown();
    let event_result = events
        .as_mut()
        .map_or(Ok(()), |writer| {
            writer
                .diagnostics(&diagnostics)
                .and_then(|()| writer.flush())
        })
        .map_err(HeadlessDirectError::Events);
    let sink_result = sink.close().map_err(HeadlessDirectError::Sink);
    let worker_result = worker_result.map_err(HeadlessDirectError::Worker);
    outcome
        .and(signalling_result)
        .and(event_result)
        .and(sink_result)
        .and(worker_result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogEvent {
    SeatAssigned(u8),
    Connected,
    Lost,
    Muted(bool),
}

struct Step {
    log: Vec<LogEvent>,
    stats_due: bool,
    failure: Option<WorkerError>,
}

struct Lifecycle {
    start: Instant,
    pacing_start: Option<Instant>,
    active_attempt: Option<u64>,
    last_muted: bool,
    drain_deadline: Option<Instant>,
    finish_signalled: bool,
    lost_logged: bool,
    stats_emitted: u64,
}

impl Lifecycle {
    fn new(start: Instant) -> Self {
        Self {
            start,
            pacing_start: None,
            active_attempt: None,
            last_muted: false,
            drain_deadline: None,
            finish_signalled: false,
            lost_logged: false,
            stats_emitted: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn observe(
        &mut self,
        now: Instant,
        events: &[WorkerEvent],
        connection: ConnectionState,
        attempt_id: u64,
        local_seat: u8,
        peer_muted: bool,
        worker_error: Option<WorkerError>,
    ) -> Step {
        let mut log = Vec::new();
        let mut failure = None;
        for event in events {
            match *event {
                WorkerEvent::Waiting { attempt_id } => {
                    if self
                        .active_attempt
                        .is_some_and(|active| attempt_id > active)
                    {
                        self.begin_peer_close(now, &mut log);
                    }
                }
                WorkerEvent::SecureReady {
                    attempt_id,
                    local_seat,
                    peer_muted,
                    ..
                } => self.apply_ready(now, attempt_id, local_seat, peer_muted, &mut log),
                WorkerEvent::PeerMuted { attempt_id, muted }
                    if self.active_attempt == Some(attempt_id) =>
                {
                    self.apply_muted(muted, &mut log)
                }
                WorkerEvent::Closed { attempt_id } if self.active_attempt == Some(attempt_id) => {
                    self.begin_peer_close(now, &mut log)
                }
                WorkerEvent::Closed { .. } if self.active_attempt.is_none() => {
                    failure = Some(setup_failure())
                }
                WorkerEvent::Failed { error, .. } => failure = Some(error),
                _ => {}
            }
        }

        match connection {
            ConnectionState::SecureReady if self.active_attempt.is_none() => {
                self.apply_ready(now, attempt_id, local_seat, peer_muted, &mut log);
            }
            ConnectionState::Closed if self.active_attempt.is_some() => {
                self.begin_peer_close(now, &mut log);
            }
            ConnectionState::Closed => failure = Some(setup_failure()),
            ConnectionState::Waiting
                if self
                    .active_attempt
                    .is_some_and(|active| attempt_id > active) =>
            {
                self.begin_peer_close(now, &mut log);
            }
            ConnectionState::Failed => {
                failure = worker_error.or(failure);
            }
            _ => {}
        }
        self.apply_muted(peer_muted, &mut log);

        let elapsed_secs = now.saturating_duration_since(self.start).as_secs();
        let stats_due = elapsed_secs > self.stats_emitted;
        if stats_due {
            self.stats_emitted += 1;
        }
        Step {
            log,
            stats_due,
            failure,
        }
    }

    fn apply_ready(
        &mut self,
        now: Instant,
        attempt_id: u64,
        local_seat: u8,
        peer_muted: bool,
        log: &mut Vec<LogEvent>,
    ) {
        if self.active_attempt.is_some() {
            return;
        }
        self.active_attempt = Some(attempt_id);
        self.pacing_start = Some(now);
        log.push(LogEvent::SeatAssigned(local_seat));
        log.push(LogEvent::Connected);
        self.apply_muted(peer_muted, log);
    }

    fn apply_muted(&mut self, muted: bool, log: &mut Vec<LogEvent>) {
        if self.active_attempt.is_some() && muted != self.last_muted {
            self.last_muted = muted;
            log.push(LogEvent::Muted(muted));
        }
    }

    fn begin_peer_close(&mut self, now: Instant, log: &mut Vec<LogEvent>) {
        self.begin_drain(now);
        if !self.lost_logged {
            self.lost_logged = true;
            log.push(LogEvent::Lost);
        }
    }

    fn begin_drain(&mut self, now: Instant) {
        if self.drain_deadline.is_none() {
            self.drain_deadline = Some(now + DRAIN);
        }
    }

    fn pacing_elapsed(&self, now: Instant) -> Option<Duration> {
        if self.drain_deadline.is_some() {
            None
        } else {
            self.pacing_start
                .map(|start| now.saturating_duration_since(start))
        }
    }

    fn begin_local_eof(&mut self, now: Instant) -> bool {
        if self.finish_signalled {
            return false;
        }
        self.finish_signalled = true;
        self.begin_drain(now);
        true
    }

    fn draining(&self) -> bool {
        self.drain_deadline.is_some()
    }

    fn drain_complete(&self, now: Instant) -> bool {
        self.drain_deadline.is_some_and(|deadline| now >= deadline)
    }
}

fn setup_failure() -> WorkerError {
    WorkerError {
        category: crate::net::direct::WorkerErrorCategory::Engine,
        message: "direct secure engine failed",
        errno: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::net::{SocketAddr, TcpStream};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::mpsc::sync_channel;
    use std::thread;

    use crate::audio::brir::Brirs;
    use crate::audio::playback::{LiveCore, live_core};
    use crate::net::direct::{
        JoinError, SessionInput, WorkerErrorCategory, WorkerEvent, join_loopback,
        prepare_mint_loopback,
    };
    use rustix::io::Errno;

    fn at(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    fn worker_error() -> WorkerError {
        WorkerError {
            category: WorkerErrorCategory::Engine,
            message: "direct secure engine failed",
            errno: None,
        }
    }

    #[test]
    fn file_source_retries_unaccepted_suffix_before_finish() {
        let samples = [0.0, 1.0, 2.0, 3.0, 4.0];
        let limits = [2, 0, 1, 2];
        let mut pending = FileSourceEnqueue::default();
        let mut actual = Vec::new();

        for (index, limit) in limits.into_iter().enumerate() {
            let due = if index == 0 { samples.as_slice() } else { &[] };
            let finish = pending
                .step(due, true, |suffix| {
                    let accepted = suffix.len().min(limit);
                    actual.extend_from_slice(&suffix[..accepted]);
                    Ok::<_, ()>(accepted)
                })
                .unwrap();
            assert_eq!(finish, index == limits.len() - 1);
        }

        assert_eq!(actual, samples);
    }

    #[test]
    fn no_pre_ready_pacing_or_announcement_then_seat_immediately_precedes_connected() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        let waiting = lifecycle.observe(
            at(start, 10),
            &[],
            ConnectionState::Waiting,
            0,
            0,
            false,
            None,
        );
        assert!(waiting.log.is_empty());
        assert_eq!(lifecycle.pacing_elapsed(at(start, 10)), None);

        let ready = lifecycle.observe(
            at(start, 20),
            &[],
            ConnectionState::SecureReady,
            0,
            1,
            false,
            None,
        );
        assert_eq!(ready.log, [LogEvent::SeatAssigned(1), LogEvent::Connected]);
        assert_eq!(
            lifecycle.pacing_elapsed(at(start, 20)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn pre_ready_close_is_a_setup_failure_without_announcement_or_pacing() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        let closed = lifecycle.observe(
            at(start, 10),
            &[],
            ConnectionState::Closed,
            0,
            1,
            false,
            None,
        );

        assert_eq!(closed.failure, Some(worker_error()));
        assert!(closed.log.is_empty());
        assert_eq!(lifecycle.pacing_elapsed(at(start, 10)), None);
    }

    #[test]
    fn pre_ready_failure_is_terminal_without_announcement_or_pacing() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        let error = worker_error();
        let failed = lifecycle.observe(
            at(start, 10),
            &[WorkerEvent::Failed {
                attempt_id: 0,
                error,
            }],
            ConnectionState::Failed,
            0,
            1,
            false,
            Some(error),
        );

        assert_eq!(failed.failure, Some(error));
        assert!(failed.log.is_empty());
        assert_eq!(lifecycle.pacing_elapsed(at(start, 10)), None);
    }

    #[test]
    fn secure_ready_is_flushed_before_same_batch_failure_without_pacing() {
        let start = Instant::now();
        let now = at(start, 10);
        let error = worker_error();
        let signalling_error = WorkerError {
            category: WorkerErrorCategory::Signalling,
            message: "direct signalling validation failed",
            errno: None,
        };
        let mut lifecycle = Lifecycle::new(start);
        let step = lifecycle.observe(
            now,
            &[
                WorkerEvent::SecureReady {
                    attempt_id: 0,
                    local_seat: 1,
                    peer_seat: 0,
                    peer_muted: false,
                },
                WorkerEvent::Failed {
                    attempt_id: 0,
                    error,
                },
            ],
            ConnectionState::Failed,
            0,
            1,
            false,
            Some(error),
        );
        let stopped = Arc::new(AtomicBool::new(false));
        let mut output = FlushRecordingWriter {
            stopped: stopped.clone(),
            ..FlushRecordingWriter::default()
        };
        let mut writer = EventWriter::new(start, &mut output);

        let action = apply_step(
            now,
            &step,
            false,
            || {
                stopped.store(true, Ordering::Release);
                Err(signalling_error)
            },
            Some(&mut writer),
        )
        .unwrap();

        assert!(stopped.load(Ordering::Acquire));
        assert_eq!(
            output.bytes,
            b"{\"event\":\"seat_assigned\",\"t\":10,\"seat\":1}\n\
              {\"event\":\"peer_connected\",\"t\":10}\n"
        );
        assert_eq!(output.flushes, 1);

        let mut paced = false;
        let mut sink_ran = false;
        {
            let mut pace = || paced = true;
            let mut run_sink = || sink_ran = true;
            match action {
                TickAction::Continue => {
                    pace();
                    run_sink();
                }
                TickAction::Fail(actual) => assert_eq!(actual, error),
            }
        }
        assert!(!paced);
        assert!(!sink_ran);

        let signalling_only = Step {
            log: Vec::new(),
            stats_due: false,
            failure: None,
        };
        assert_eq!(
            apply_step::<Vec<u8>>(now, &signalling_only, true, || Err(signalling_error), None,)
                .unwrap(),
            TickAction::Fail(signalling_error)
        );
    }

    #[test]
    fn eof_finishes_once_and_uses_one_finite_drain() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        lifecycle.observe(start, &[], ConnectionState::SecureReady, 0, 0, false, None);

        assert!(lifecycle.begin_local_eof(at(start, 100)));
        assert!(!lifecycle.begin_local_eof(at(start, 110)));
        assert!(!lifecycle.drain_complete(at(start, 349)));
        assert!(lifecycle.drain_complete(at(start, 350)));
        assert_eq!(lifecycle.pacing_elapsed(at(start, 120)), None);
    }

    #[test]
    fn clean_close_edge_survives_immediate_minter_waiting_transition() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        lifecycle.observe(start, &[], ConnectionState::SecureReady, 0, 0, false, None);
        let closed = lifecycle.observe(
            at(start, 10),
            &[
                WorkerEvent::Closed { attempt_id: 0 },
                WorkerEvent::Waiting { attempt_id: 1 },
            ],
            ConnectionState::Waiting,
            1,
            0,
            false,
            None,
        );

        assert_eq!(closed.log, [LogEvent::Lost]);
        assert!(!lifecycle.drain_complete(at(start, 259)));
        assert!(lifecycle.drain_complete(at(start, 260)));
    }

    #[test]
    fn polled_attempt_change_and_failed_state_are_fallbacks_for_dropped_edges() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        lifecycle.observe(start, &[], ConnectionState::SecureReady, 0, 0, false, None);
        let closed = lifecycle.observe(
            at(start, 10),
            &[],
            ConnectionState::Waiting,
            1,
            0,
            false,
            None,
        );
        assert_eq!(closed.log, [LogEvent::Lost]);

        let failed = lifecycle.observe(
            at(start, 20),
            &[],
            ConnectionState::Failed,
            1,
            0,
            false,
            Some(worker_error()),
        );
        assert_eq!(failed.failure, Some(worker_error()));
    }

    #[tokio::test]
    async fn headless_minter_stops_signalling_during_single_session_peer_close_drain() {
        let fixture = Fixture::new("one-session");
        let source_path = fixture.path().join("source.wav");
        let joiner_source_path = fixture.path().join("joiner-source.wav");
        write_silent_source(&source_path, 3 * 48_000);
        write_silent_source(&joiner_source_path, 480);
        let source = Source::load(&source_path).unwrap();
        let start = Instant::now();
        let LiveCore {
            renderer,
            playout,
            reset,
            underruns,
            ..
        } = live_core(48_000, 2, 12_000, 1, 1);
        let sink = Sink::new(renderer, start, start, None).unwrap();
        let input = SessionInput {
            local_addresses: vec!["127.0.0.1".parse().unwrap()].into(),
            capture_rate: source.rate(),
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout,
            reset,
            playout_overflows: Arc::new(AtomicU64::new(0)),
            stun_servers: Vec::new(),
        };
        let (prepared, minted) = prepare_mint_loopback(input).unwrap();
        let endpoint = minted.endpoint();
        let uri = minted.uri();
        let link_path = fixture.path().join("link");
        let recorded = SharedWriter::default();
        let observer = recorded.clone();

        let controller = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let (first, renderer, underruns) = loop {
                let LiveCore {
                    renderer,
                    playout,
                    reset,
                    underruns,
                    ..
                } = live_core(48_000, 2, 12_000, 1, 1);
                let input = SessionInput {
                    local_addresses: vec!["127.0.0.1".parse().unwrap()].into(),
                    capture_rate: 48_000,
                    output_rate: 48_000,
                    brirs: Brirs::prepare(48_000).unwrap(),
                    playout,
                    reset,
                    playout_overflows: Arc::new(AtomicU64::new(0)),
                    stun_servers: Vec::new(),
                };
                match join_loopback(input, &uri) {
                    Ok(joiner) => break (joiner, renderer, underruns),
                    Err(JoinError::Setup) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("initial join failed: {error}"),
                }
            };
            wait_for(|| {
                first.connection() == ConnectionState::SecureReady
                    && observer.contains(b"\"peer_connected\"")
            });
            let joiner_source = Source::load(&joiner_source_path).unwrap();
            let joiner_sink = Sink::new(renderer, start, Instant::now(), None).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(run_joiner::<Vec<u8>>(
                    start,
                    first,
                    None,
                    joiner_source,
                    joiner_sink,
                    None,
                    underruns,
                ))
                .unwrap();

            while !observer.contains(b"\"peer_lost\"") {
                match join_loopback(session_input(), &uri) {
                    Err(JoinError::Full | JoinError::Unreachable | JoinError::Setup) => {}
                    Err(error) => panic!("replacement join failed unexpectedly: {error}"),
                    Ok(replacement) => {
                        let _ = replacement.shutdown();
                        panic!("replacement session reached authenticated setup");
                    }
                }
                assert!(Instant::now() < deadline, "peer close was not observed");
            }
            assert!(
                TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err(),
                "signalling listener survived the headless drain"
            );
        });

        let result = run_minter(
            start,
            prepared,
            minted,
            link_path,
            None,
            source,
            sink,
            Some(EventWriter::new(start, recorded.clone())),
            underruns,
        )
        .await;
        controller.join().unwrap();

        result.unwrap();
        let bytes = recorded.bytes();
        assert_eq!(count_bytes(&bytes, b"\"seat_assigned\""), 1);
        assert_eq!(count_bytes(&bytes, b"\"peer_connected\""), 1);
        assert_eq!(count_bytes(&bytes, b"\"peer_lost\""), 1);
    }

    #[test]
    fn queued_connection_is_accepted_after_headless_one_session_policy_is_armed() {
        let fixture = Fixture::new("queued-before-activation");
        let destination = fixture.path().join("link");
        let (prepared, minted) = prepare_mint_loopback(session_input()).unwrap();
        let uri = minted.uri();
        let (started_tx, started_rx) = sync_channel(0);
        let join_uri = uri.clone();
        let join_thread = thread::spawn(move || {
            started_tx.send(()).unwrap();
            join_loopback(session_input(), &join_uri)
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        let mut events = Some(EventWriter::new(start, Vec::new()));

        let (mut minter, published) =
            publish_and_activate(prepared, minted, &destination, &mut events).unwrap();
        let joiner = join_thread.join().unwrap().unwrap();
        wait_for(|| {
            minter.connection() == ConnectionState::SecureReady
                && joiner.connection() == ConnectionState::SecureReady
        });
        minter.drain_events();

        joiner.shutdown().value.unwrap();
        wait_for(|| minter.connection() == ConnectionState::Closed);

        assert!(matches!(
            join_loopback(session_input(), &uri),
            Err(JoinError::Full)
        ));
        minter.shutdown().value.unwrap();
        published.cleanup().unwrap();
    }

    #[test]
    fn unwritable_mint_rolls_back_without_event_file_or_listener() {
        let fixture = Fixture::new("unwritable");
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let destination = fixture.path().join("link");
        let (prepared, minted) = prepare_mint_loopback(partially_bindable_input()).unwrap();
        let endpoint = minted.endpoint();
        let start = Instant::now();
        let mut events = Some(EventWriter::new(start, Vec::new()));

        let result = publish_and_activate(prepared, minted, &destination, &mut events);

        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(result, Err(HeadlessDirectError::Publish(_))));
        assert_setup_diagnostics_without_link_minted(&events.unwrap().into_inner(), endpoint);
        assert!(!destination.exists());
        assert!(TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err());
    }

    #[test]
    fn rollback_preserves_primary_error_when_cleanup_fails() {
        let fixture = Fixture::new("cleanup-failure");
        let destination = fixture.path().join("link");
        let (prepared, minted) = prepare_mint_loopback(session_input()).unwrap();
        minted.replace_file(&destination).unwrap();
        let published = PublishedLink {
            minted,
            path: destination,
            cleanup: true,
        };
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o000)).unwrap();

        let result = cleanup_after_failure(
            published,
            HeadlessDirectError::Events(io::Error::other("primary")),
        );

        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(result, HeadlessDirectError::Events(_)));
        drop(prepared);
    }

    #[test]
    fn finish_stops_signalling_and_writes_worker_exit_before_events_and_finalises_sink_afterwards()
    {
        for primary in [None, Some("primary")] {
            let fixture = Fixture::new("finish-order");
            let sink_path = fixture.path().join("sink.wav");
            let (prepared, minted) = prepare_mint_loopback(session_input()).unwrap();
            let endpoint = minted.endpoint();
            let handle = prepared.activate_one_session().unwrap();
            let start = Instant::now();
            let LiveCore { renderer, .. } = live_core(48_000, 2, 12_000, 1, 1);
            let sink = Sink::new(renderer, start, start, Some(&sink_path)).unwrap();
            let flushed = Arc::new(AtomicBool::new(false));
            let events = EventWriter::new(
                start,
                FinishOrderWriter {
                    endpoint,
                    sink_path: sink_path.clone(),
                    flushed: flushed.clone(),
                    bytes: Vec::new(),
                },
            );
            let outcome = primary.map_or(Ok(()), |message| {
                Err(HeadlessDirectError::Events(io::Error::other(message)))
            });

            let result = finish(outcome, handle, sink, Some(events));

            match primary {
                None => assert!(result.is_ok()),
                Some(primary) => assert!(matches!(
                    result,
                    Err(HeadlessDirectError::Events(error)) if error.to_string() == primary
                )),
            }
            assert!(flushed.load(Ordering::Acquire));
            let reader = hound::WavReader::open(&sink_path).unwrap();
            assert_eq!(reader.len(), 0);
            assert!(fs::metadata(&sink_path).unwrap().len() > 0);
            assert!(TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err());
        }
    }

    #[test]
    fn stats_carry_the_worker_receive_error_count() {
        let (prepared, _minted) = prepare_mint_loopback(session_input()).unwrap();
        let handle = prepared.activate_one_session().unwrap();
        handle
            .inject_receive_errors(Errno::HOSTUNREACH.raw_os_error(), 3)
            .unwrap();
        wait_for(|| handle.receive_errors() == 3);
        let start = Instant::now();
        let mut writer = EventWriter::new(start, Vec::new());

        write_stats(&mut writer, start, &AtomicU64::new(2), &handle).unwrap();

        assert_eq!(
            writer.into_inner(),
            b"{\"event\":\"stats\",\"t\":0,\"underruns\":2,\"outbound_overflows\":0,\
              \"playout_overflows\":0,\"receive_errors\":3,\"send_failures\":0,\"concealed\":0,\"playout_delay_ms\":0}\n"
        );
        handle.shutdown().value.unwrap();
    }

    #[test]
    fn event_flush_failure_removes_publication_and_closes_listener() {
        let fixture = Fixture::new("flush");
        let destination = fixture.path().join("link");
        let (prepared, minted) = prepare_mint_loopback(session_input()).unwrap();
        let endpoint = minted.endpoint();
        let start = Instant::now();
        let mut events = Some(EventWriter::new(start, FlushFailure::default()));

        let result = publish_and_activate(prepared, minted, &destination, &mut events);

        assert!(matches!(result, Err(HeadlessDirectError::Events(_))));
        assert!(!destination.exists());
        assert!(TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err());
    }

    #[test]
    fn symlink_mint_rolls_back_without_event_listener_or_target_damage() {
        let fixture = Fixture::new("symlink");
        let target = fixture.path().join("target");
        let destination = fixture.path().join("link");
        fs::write(&target, b"owned by somebody else").unwrap();
        symlink(&target, &destination).unwrap();
        let (prepared, minted) = prepare_mint_loopback(partially_bindable_input()).unwrap();
        let endpoint = minted.endpoint();
        let start = Instant::now();
        let mut events = Some(EventWriter::new(start, Vec::new()));

        let result = publish_and_activate(prepared, minted, &destination, &mut events);

        assert!(matches!(result, Err(HeadlessDirectError::Publish(_))));
        assert_setup_diagnostics_without_link_minted(&events.unwrap().into_inner(), endpoint);
        assert_eq!(fs::read(&target).unwrap(), b"owned by somebody else");
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_err());
    }

    #[derive(Default)]
    struct FlushRecordingWriter {
        bytes: Vec<u8>,
        flushes: usize,
        stopped: Arc<AtomicBool>,
    }

    impl io::Write for FlushRecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(self.stopped.load(Ordering::Acquire));
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            assert!(self.stopped.load(Ordering::Acquire));
            self.flushes += 1;
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl SharedWriter {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }

        fn contains(&self, needle: &[u8]) -> bool {
            self.0
                .lock()
                .unwrap()
                .windows(needle.len())
                .any(|window| window == needle)
        }
    }

    impl io::Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn assert_setup_diagnostics_without_link_minted(bytes: &[u8], endpoint: SocketAddr) {
        let log = String::from_utf8(bytes.to_vec()).unwrap();
        let events: Vec<_> = log
            .lines()
            .filter_map(|line| line.split('"').nth(3))
            .collect();
        assert_eq!(events, ["addresses", "bind_failed", "link_endpoints"]);
        assert!(log.contains("\"addresses\":[\"127.0.0.1\",\"192.0.2.1\"]"));
        assert!(log.contains("\"address\":\"192.0.2.1\",\"socket\":\"udp\""));
        assert!(log.contains(&format!("\"endpoints\":[\"{endpoint}\"]")));
    }

    fn count_bytes(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|window| *window == needle)
            .count()
    }

    fn write_silent_source(path: &Path, frames: usize) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..frames {
            writer.write_sample(0.0_f32).unwrap();
        }
        writer.finalize().unwrap();
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(Instant::now() < deadline, "condition missed local deadline");
            thread::sleep(Duration::from_millis(1));
        }
    }

    struct FinishOrderWriter {
        endpoint: SocketAddr,
        sink_path: PathBuf,
        flushed: Arc<AtomicBool>,
        bytes: Vec<u8>,
    }

    impl io::Write for FinishOrderWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            assert!(
                count_bytes(&self.bytes, b"{\"event\":\"worker_exit\",") == 1,
                "worker exit was not written before the final event flush"
            );
            assert!(
                TcpStream::connect_timeout(&self.endpoint, Duration::from_millis(100)).is_err(),
                "signalling listener was open during final event flush"
            );
            assert_eq!(
                fs::metadata(&self.sink_path)?.len(),
                0,
                "sink was finalised before final event flush"
            );
            self.flushed.store(true, Ordering::Release);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FlushFailure(Vec<u8>);

    impl io::Write for FlushFailure {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if count_bytes(&self.0, b"\"link_minted\"") == 0 {
                return Ok(());
            }
            Err(io::Error::other("injected flush failure"))
        }
    }

    fn session_input() -> SessionInput {
        let LiveCore { playout, reset, .. } = live_core(48_000, 2, 12_000, 1, 1);
        SessionInput {
            local_addresses: vec!["127.0.0.1".parse().unwrap()].into(),
            capture_rate: 48_000,
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout,
            reset,
            playout_overflows: Arc::new(AtomicU64::new(0)),
            stun_servers: Vec::new(),
        }
    }

    fn partially_bindable_input() -> SessionInput {
        let mut input = session_input();
        input.local_addresses = ["127.0.0.1", "192.0.2.1"]
            .map(|address| address.parse().unwrap())
            .to_vec()
            .into();
        input
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "resonance-direct-headless-{}-{name}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn each_reply_submission_is_tried_once_even_when_refused() {
        let fixture = Fixture::new("reply-inbox");
        let path = fixture.path().join("reply");
        let start = Instant::now();
        let mut inbox = ReplyInbox::new(path.clone());
        let mut tried = Vec::new();
        let mut poll = |millis| {
            inbox.poll(at(start, millis), |code| {
                tried.push(code.to_owned());
                Err(ReplyError::Busy)
            })
        };

        poll(1_000);
        fs::write(&path, "first").unwrap();
        poll(2_000);
        poll(3_000);
        std::thread::sleep(Duration::from_millis(5));
        fs::write(&path, "first").unwrap();
        poll(4_000);
        fs::write(&path, "second").unwrap();
        poll(4_001);
        poll(5_000);

        assert_eq!(tried, ["first", "first", "second"]);
    }
}
