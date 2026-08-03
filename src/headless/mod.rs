pub(crate) mod direct;
pub(crate) mod events;
pub(crate) mod sink;
pub(crate) mod source;

use std::io;
use std::time::{Duration, Instant};

use tokio::time::interval;

use crate::headless::events::EventWriter;
use crate::headless::sink::{Sink, SinkError};
use crate::headless::source::Source;
use crate::net::session::Connection;
use crate::net::thread::{NetworkHandle, PeerEvent, seat_conflict_message};

const TICK: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub(crate) enum HeadlessError {
    Sink(SinkError),
    Events(io::Error),
    SeatConflict(u8),
}

impl HeadlessError {
    pub(crate) fn message(&self) -> String {
        match self {
            HeadlessError::Sink(err) => err.message(),
            HeadlessError::Events(err) => format!("Could not write the event log: {err}."),
            HeadlessError::SeatConflict(seat) => seat_conflict_message(*seat),
        }
    }
}

pub(crate) async fn run<W: io::Write>(
    start: Instant,
    mut handle: NetworkHandle,
    mut source: Source,
    mut sink: Sink,
    mut events: Option<EventWriter<W>>,
) -> Result<(), HeadlessError> {
    let mut lifecycle = Lifecycle::new(start);
    let mut ticker = interval(TICK);
    loop {
        ticker.tick().await;
        let now = Instant::now();
        let peer_events = handle.drain_events();
        let step = lifecycle.step(
            now,
            &peer_events,
            handle.connection(),
            handle.peer_muted(),
            handle.peer_ever_gone(),
            source.finished(),
        );

        if let Some(elapsed) = lifecycle.pacing_elapsed(now) {
            let due = source.due(elapsed);
            if !due.is_empty() {
                handle.push_samples(due);
            }
        }
        if step.stop_sending {
            handle.stop_sending();
        }

        sink.run_to(now).map_err(HeadlessError::Sink)?;

        if let Some(events) = events.as_mut() {
            for entry in &step.log {
                match entry {
                    LogEvent::Connected => {
                        events.peer_connected(now).map_err(HeadlessError::Events)?
                    }
                    LogEvent::Lost => events.peer_lost(now).map_err(HeadlessError::Events)?,
                    LogEvent::Muted(muted) => events
                        .peer_muted(now, *muted)
                        .map_err(HeadlessError::Events)?,
                }
            }
            if step.stats_due {
                events
                    .stats(
                        now,
                        handle.underruns(),
                        handle.outbound_overflows(),
                        handle.playout_overflows(),
                        handle.malformed(),
                        handle.stale(),
                    )
                    .map_err(HeadlessError::Events)?;
            }
        }

        // The loser's verdict is a polled terminal state, never trusted to the event ring.
        if let Some(seat) = handle.seat_conflict() {
            if let Some(mut events) = events.take() {
                let _ = events.flush();
            }
            handle.shutdown();
            return Err(HeadlessError::SeatConflict(seat));
        }

        if step.exit {
            if let Some(mut events) = events {
                events.flush().map_err(HeadlessError::Events)?;
            }
            sink.close().map_err(HeadlessError::Sink)?;
            handle.shutdown();
            return Ok(());
        }
    }
}

pub(crate) struct Lifecycle {
    start: Instant,
    pacing_start: Option<Instant>,
    known_connection: Connection,
    last_muted: bool,
    ever_connected: bool,
    exit_latched: bool,
    stop_signalled: bool,
    stats_emitted: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogEvent {
    Connected,
    Lost,
    Muted(bool),
}

pub(crate) struct Step {
    pub(crate) log: Vec<LogEvent>,
    pub(crate) stop_sending: bool,
    pub(crate) stats_due: bool,
    pub(crate) exit: bool,
}

impl Lifecycle {
    pub(crate) fn new(start: Instant) -> Self {
        Self {
            start,
            pacing_start: None,
            known_connection: Connection::Waiting,
            last_muted: false,
            ever_connected: false,
            exit_latched: false,
            stop_signalled: false,
            stats_emitted: 0,
        }
    }

    // The ordered transition events are exactly-once and change-only from the session, so they
    // are applied first, in order; the polled levels then run through the same edge machine as a
    // fallback for any event the best-effort ring dropped.
    pub(crate) fn step(
        &mut self,
        now: Instant,
        events: &[PeerEvent],
        connection: Connection,
        peer_muted: bool,
        ever_gone: bool,
        source_finished: bool,
    ) -> Step {
        let mut log = Vec::new();
        for event in events {
            match event {
                PeerEvent::Connected => self.apply_connection(now, Connection::Connected, &mut log),
                PeerEvent::Gone => self.apply_connection(now, Connection::Gone, &mut log),
                PeerEvent::Muted(muted) => self.apply_muted(*muted, &mut log),
                PeerEvent::PeerSeat(_) => {}
            }
        }
        self.apply_connection(now, connection, &mut log);
        self.apply_muted(peer_muted, &mut log);

        let stop_sending = source_finished && !self.stop_signalled;
        self.stop_signalled |= stop_sending;

        let elapsed_secs = now.saturating_duration_since(self.start).as_secs();
        let stats_due = elapsed_secs > self.stats_emitted;
        if stats_due {
            self.stats_emitted += 1;
        }

        // A gone edge latches exit inside apply_connection; the sticky flag covers the theoretical
        // case where the ring dropped the gone event and the polled level already recovered.
        self.exit_latched |= self.ever_connected && ever_gone;

        Step {
            log,
            stop_sending,
            stats_due,
            exit: self.exit_latched,
        }
    }

    fn apply_connection(&mut self, now: Instant, connection: Connection, log: &mut Vec<LogEvent>) {
        match connection {
            Connection::Connected if self.known_connection != Connection::Connected => {
                log.push(LogEvent::Connected);
                self.known_connection = Connection::Connected;
                self.ever_connected = true;
                self.pacing_start.get_or_insert(now);
            }
            Connection::Gone if self.known_connection != Connection::Gone => {
                if self.ever_connected {
                    log.push(LogEvent::Lost);
                    self.exit_latched = true;
                }
                self.known_connection = Connection::Gone;
            }
            _ => {}
        }
    }

    fn apply_muted(&mut self, muted: bool, log: &mut Vec<LogEvent>) {
        if muted != self.last_muted {
            log.push(LogEvent::Muted(muted));
            self.last_muted = muted;
        }
    }

    pub(crate) fn pacing_elapsed(&self, now: Instant) -> Option<Duration> {
        self.pacing_start
            .map(|start| now.saturating_duration_since(start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    // The level-driven (fallback) path: no ordered events, only the polled atomics.
    fn polled(
        life: &mut Lifecycle,
        now: Instant,
        connection: Connection,
        peer_muted: bool,
        ever_gone: bool,
        source_finished: bool,
    ) -> Step {
        life.step(now, &[], connection, peer_muted, ever_gone, source_finished)
    }

    #[test]
    fn no_pacing_before_first_connected() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);

        polled(
            &mut life,
            at(start, 100),
            Connection::Waiting,
            false,
            false,
            false,
        );
        assert!(life.pacing_elapsed(at(start, 100)).is_none());

        let connected_at = at(start, 500);
        let step = polled(
            &mut life,
            connected_at,
            Connection::Connected,
            false,
            false,
            false,
        );
        assert_eq!(step.log, vec![LogEvent::Connected]);
        assert_eq!(life.pacing_elapsed(connected_at), Some(Duration::ZERO));
        assert_eq!(
            life.pacing_elapsed(connected_at + Duration::from_millis(30)),
            Some(Duration::from_millis(30)),
            "pacing is measured from the connected tick's now"
        );
    }

    #[test]
    fn eof_triggers_stop_sending_exactly_once() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Connected, false, false, false);

        let mut count = 0;
        for i in 1..=10 {
            if polled(
                &mut life,
                at(start, 10 * i),
                Connection::Connected,
                false,
                false,
                true,
            )
            .stop_sending
            {
                count += 1;
            }
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn waiting_only_never_exits() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        for i in 0..5 {
            let step = polled(
                &mut life,
                at(start, 10 * i),
                Connection::Waiting,
                false,
                false,
                false,
            );
            assert!(!step.exit);
            assert!(step.log.is_empty());
        }
    }

    #[test]
    fn waiting_then_gone_without_connected_does_not_exit() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Waiting, false, false, false);
        let step = polled(
            &mut life,
            at(start, 10),
            Connection::Gone,
            false,
            false,
            false,
        );
        assert!(
            !step.exit,
            "the ever_connected guard blocks a Waiting->Gone exit"
        );
        assert!(step.log.is_empty());
    }

    #[test]
    fn connected_then_gone_exits_and_loses_same_tick() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Connected, false, false, false);
        let step = polled(
            &mut life,
            at(start, 10),
            Connection::Gone,
            false,
            true,
            false,
        );
        assert_eq!(step.log, vec![LogEvent::Lost]);
        assert!(step.exit);
    }

    #[test]
    fn connected_and_lost_fire_exactly_once_across_session() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        let mut connected = 0;
        let mut lost = 0;
        let mut ms = 0;
        for (conn, ticks) in [
            (Connection::Waiting, 3),
            (Connection::Connected, 4),
            (Connection::Gone, 3),
        ] {
            for _ in 0..ticks {
                ms += 10;
                let ever_gone = conn == Connection::Gone;
                let step = polled(&mut life, at(start, ms), conn, false, ever_gone, false);
                connected += step
                    .log
                    .iter()
                    .filter(|e| **e == LogEvent::Connected)
                    .count();
                lost += step.log.iter().filter(|e| **e == LogEvent::Lost).count();
            }
        }
        assert_eq!(connected, 1);
        assert_eq!(lost, 1);
    }

    #[test]
    fn muted_decided_only_on_change() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        let mut ms = 0;
        let decided: Vec<Option<bool>> = [false, false, true, true, false]
            .into_iter()
            .map(|m| {
                ms += 10;
                let log = polled(
                    &mut life,
                    at(start, ms),
                    Connection::Connected,
                    m,
                    false,
                    false,
                )
                .log;
                log.iter().find_map(|e| match e {
                    LogEvent::Muted(b) => Some(*b),
                    _ => None,
                })
            })
            .collect();
        assert_eq!(decided, vec![None, None, Some(true), None, Some(false)]);
    }

    #[test]
    fn stats_due_once_per_elapsed_second() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        let mut due_at = Vec::new();
        for i in 1..=35 {
            let ms = 100 * i;
            if polled(
                &mut life,
                at(start, ms),
                Connection::Waiting,
                false,
                false,
                false,
            )
            .stats_due
            {
                due_at.push(ms);
            }
        }
        assert_eq!(due_at, vec![1000, 2000, 3000]);
    }

    #[test]
    fn late_tick_crossing_two_seconds_emits_one_per_tick() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        let due = |life: &mut Lifecycle, ms| {
            polled(
                life,
                at(start, ms),
                Connection::Waiting,
                false,
                false,
                false,
            )
            .stats_due
        };
        assert!(!due(&mut life, 500));
        assert!(due(&mut life, 2500), "a late tick emits one crossing");
        assert!(
            due(&mut life, 2600),
            "the next tick catches up the second crossing"
        );
        assert!(!due(&mut life, 2700), "no double-emit once caught up");
    }

    #[test]
    fn exit_fires_while_source_unfinished() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Connected, false, false, false);
        let step = polled(
            &mut life,
            at(start, 10),
            Connection::Gone,
            false,
            true,
            false,
        );
        assert!(step.exit);
        assert!(
            !step.stop_sending,
            "an unfinished source never signals stop"
        );
    }

    #[test]
    fn pacing_start_latches_once_across_reconnect() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(
            &mut life,
            at(start, 100),
            Connection::Connected,
            false,
            false,
            false,
        );
        assert_eq!(life.pacing_elapsed(at(start, 100)), Some(Duration::ZERO));

        polled(
            &mut life,
            at(start, 200),
            Connection::Gone,
            false,
            true,
            false,
        );
        polled(
            &mut life,
            at(start, 300),
            Connection::Connected,
            false,
            false,
            false,
        );
        assert_eq!(
            life.pacing_elapsed(at(start, 300)),
            Some(Duration::from_millis(200)),
            "pacing measures from the first connected, not the reconnect"
        );
    }

    #[test]
    fn flap_within_one_tick_logs_lost_then_connected_and_exits() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Connected, false, false, false);
        let step = life.step(
            at(start, 10),
            &[PeerEvent::Gone, PeerEvent::Connected],
            Connection::Connected,
            false,
            true,
            false,
        );
        assert_eq!(step.log, vec![LogEvent::Lost, LogEvent::Connected]);
        assert!(step.exit);
    }

    #[test]
    fn mute_burst_within_one_tick_logs_both_in_order() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Connected, false, false, false);
        let step = life.step(
            at(start, 10),
            &[PeerEvent::Muted(true), PeerEvent::Muted(false)],
            Connection::Connected,
            false,
            false,
            false,
        );
        assert_eq!(
            step.log,
            vec![LogEvent::Muted(true), LogEvent::Muted(false)]
        );
    }

    #[test]
    fn polled_gone_fallback_logs_lost_and_exits() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Connected, false, false, false);
        // No events and no sticky flag: the polled level alone drives the gone edge.
        let step = polled(
            &mut life,
            at(start, 10),
            Connection::Gone,
            false,
            false,
            false,
        );
        assert_eq!(step.log, vec![LogEvent::Lost]);
        assert!(step.exit);
    }

    #[test]
    fn sticky_ever_gone_exits_without_a_duplicate_lost() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        polled(&mut life, start, Connection::Connected, false, false, false);
        // The polled level already recovered to Connected, but the sticky flag is set.
        let step = polled(
            &mut life,
            at(start, 10),
            Connection::Connected,
            false,
            true,
            false,
        );
        assert!(
            step.log.is_empty(),
            "known stays Connected, so no Lost edge fires"
        );
        assert!(step.exit, "the sticky ever-gone flag still latches exit");
    }

    #[test]
    fn events_before_poll_avoid_a_duplicate_connected() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        let step = life.step(
            at(start, 10),
            &[PeerEvent::Connected],
            Connection::Connected,
            false,
            false,
            false,
        );
        assert_eq!(step.log, vec![LogEvent::Connected]);
    }

    // The run-loop poll itself (a verdict -> this error variant -> exit 1) is exercised end to end
    // by tests/headless_e2e.rs; here we pin the variant's message to the shared formatter.
    #[test]
    fn seat_conflict_error_message_matches_the_shared_line() {
        assert_eq!(
            HeadlessError::SeatConflict(3).message(),
            seat_conflict_message(3)
        );
    }
}
