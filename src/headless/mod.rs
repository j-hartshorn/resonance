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
use crate::net::thread::NetworkHandle;

const TICK: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub(crate) enum HeadlessError {
    Sink(SinkError),
    Events(io::Error),
}

impl HeadlessError {
    pub(crate) fn message(&self) -> String {
        match self {
            HeadlessError::Sink(err) => err.message(),
            HeadlessError::Events(err) => format!("Could not write the event log: {err}."),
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
        let step = lifecycle.step(
            now,
            handle.connection(),
            handle.peer_muted(),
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
            if step.connected {
                events.peer_connected(now).map_err(HeadlessError::Events)?;
            }
            if let Some(muted) = step.muted {
                events
                    .peer_muted(now, muted)
                    .map_err(HeadlessError::Events)?;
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
            if step.lost {
                events.peer_lost(now).map_err(HeadlessError::Events)?;
            }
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
    ever_connected: bool,
    last_connection: Connection,
    last_peer_muted: bool,
    stop_signalled: bool,
    stats_emitted: u64,
}

pub(crate) struct Step {
    pub(crate) connected: bool,
    pub(crate) lost: bool,
    pub(crate) muted: Option<bool>,
    pub(crate) stop_sending: bool,
    pub(crate) stats_due: bool,
    pub(crate) exit: bool,
}

impl Lifecycle {
    pub(crate) fn new(start: Instant) -> Self {
        Self {
            start,
            pacing_start: None,
            ever_connected: false,
            last_connection: Connection::Waiting,
            last_peer_muted: false,
            stop_signalled: false,
            stats_emitted: 0,
        }
    }

    pub(crate) fn step(
        &mut self,
        now: Instant,
        connection: Connection,
        peer_muted: bool,
        source_finished: bool,
    ) -> Step {
        let connected =
            connection == Connection::Connected && self.last_connection != Connection::Connected;
        if connected {
            self.ever_connected = true;
            self.pacing_start.get_or_insert(now);
        }
        let lost = connection == Connection::Gone
            && self.last_connection != Connection::Gone
            && self.ever_connected;
        self.last_connection = connection;

        let muted = (peer_muted != self.last_peer_muted).then_some(peer_muted);
        self.last_peer_muted = peer_muted;

        let stop_sending = source_finished && !self.stop_signalled;
        self.stop_signalled |= stop_sending;

        let elapsed_secs = now.saturating_duration_since(self.start).as_secs();
        let stats_due = elapsed_secs > self.stats_emitted;
        if stats_due {
            self.stats_emitted += 1;
        }

        let exit = self.ever_connected && connection == Connection::Gone;

        Step {
            connected,
            lost,
            muted,
            stop_sending,
            stats_due,
            exit,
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

    #[test]
    fn no_pacing_before_first_connected() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);

        life.step(at(start, 100), Connection::Waiting, false, false);
        assert!(life.pacing_elapsed(at(start, 100)).is_none());

        let connected_at = at(start, 500);
        assert!(
            life.step(connected_at, Connection::Connected, false, false)
                .connected
        );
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
        life.step(start, Connection::Connected, false, false);

        let mut count = 0;
        for i in 1..=10 {
            if life
                .step(at(start, 10 * i), Connection::Connected, false, true)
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
            let step = life.step(at(start, 10 * i), Connection::Waiting, false, false);
            assert!(!step.exit);
            assert!(!step.lost);
        }
    }

    #[test]
    fn waiting_then_gone_without_connected_does_not_exit() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        life.step(start, Connection::Waiting, false, false);
        let step = life.step(at(start, 10), Connection::Gone, false, false);
        assert!(
            !step.exit,
            "the ever_connected guard blocks a Waiting->Gone exit"
        );
        assert!(!step.lost);
    }

    #[test]
    fn connected_then_gone_exits_and_loses_same_tick() {
        let start = Instant::now();
        let mut life = Lifecycle::new(start);
        life.step(start, Connection::Connected, false, false);
        let step = life.step(at(start, 10), Connection::Gone, false, false);
        assert!(step.lost);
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
                let step = life.step(at(start, ms), conn, false, false);
                connected += step.connected as u32;
                lost += step.lost as u32;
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
                life.step(at(start, ms), Connection::Connected, m, false)
                    .muted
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
            if life
                .step(at(start, ms), Connection::Waiting, false, false)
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
            life.step(at(start, ms), Connection::Waiting, false, false)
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
        life.step(start, Connection::Connected, false, false);
        let step = life.step(at(start, 10), Connection::Gone, false, false);
        assert!(step.exit);
        assert!(
            !step.stop_sending,
            "an unfinished source never signals stop"
        );
    }
}
