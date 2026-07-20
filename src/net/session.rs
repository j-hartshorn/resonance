use std::time::{Duration, Instant};

use crate::net::protocol::Packet;
use crate::tuning::PEER_TIMEOUT_MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Connection {
    #[default]
    Waiting,
    Connected,
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Accepted,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transition {
    Connected,
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) verdict: Verdict,
    pub(crate) reset: bool,
    pub(crate) transition: Option<Transition>,
    pub(crate) mute: Option<bool>,
}

#[derive(Debug, Default)]
pub(crate) struct Session {
    epoch: u64,
    last_audio: Option<u64>,
    last_ping: Option<u64>,
    connection: Connection,
    muted: bool,
    last_accepted: Option<Instant>,
}

impl Session {
    #[allow(dead_code)]
    pub(crate) fn connection(&self) -> Connection {
        self.connection
    }

    #[allow(dead_code)]
    pub(crate) fn is_muted(&self) -> bool {
        self.muted
    }

    pub(crate) fn apply(&mut self, packet: &Packet, now: Instant) -> Outcome {
        match self.connection {
            Connection::Waiting => self.adopt(packet, now, false),
            Connection::Gone => self.adopt(packet, now, true),
            Connection::Connected => {
                let epoch = packet_epoch(packet);
                if epoch > self.epoch {
                    self.adopt(packet, now, true)
                } else if epoch < self.epoch {
                    stale()
                } else {
                    self.accept_current(packet, now)
                }
            }
        }
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Option<Transition> {
        if self.connection == Connection::Connected
            && let Some(last) = self.last_accepted
            && now.duration_since(last) >= Duration::from_millis(PEER_TIMEOUT_MS)
        {
            self.connection = Connection::Gone;
            return Some(Transition::Gone);
        }
        None
    }

    fn adopt(&mut self, packet: &Packet, now: Instant, reset: bool) -> Outcome {
        let was_connected = self.connection == Connection::Connected;
        let mute_before = self.muted;
        self.epoch = packet_epoch(packet);
        self.last_audio = None;
        self.last_ping = None;
        self.muted = false;
        match packet {
            Packet::Audio { sequence, .. } => self.last_audio = Some(*sequence),
            Packet::Ping {
                sequence, muted, ..
            } => {
                self.last_ping = Some(*sequence);
                self.muted = *muted;
            }
        }
        self.connection = Connection::Connected;
        self.last_accepted = Some(now);
        Outcome {
            verdict: Verdict::Accepted,
            reset,
            transition: (!was_connected).then_some(Transition::Connected),
            mute: (self.muted != mute_before).then_some(self.muted),
        }
    }

    fn accept_current(&mut self, packet: &Packet, now: Instant) -> Outcome {
        match packet {
            Packet::Audio { sequence, .. } => {
                if fresh(self.last_audio, *sequence) {
                    self.last_audio = Some(*sequence);
                    self.last_accepted = Some(now);
                    Outcome {
                        verdict: Verdict::Accepted,
                        reset: false,
                        transition: None,
                        mute: None,
                    }
                } else {
                    stale()
                }
            }
            Packet::Ping {
                sequence, muted, ..
            } => {
                if fresh(self.last_ping, *sequence) {
                    self.last_ping = Some(*sequence);
                    self.last_accepted = Some(now);
                    let changed = self.muted != *muted;
                    self.muted = *muted;
                    Outcome {
                        verdict: Verdict::Accepted,
                        reset: false,
                        transition: None,
                        mute: changed.then_some(*muted),
                    }
                } else {
                    stale()
                }
            }
        }
    }
}

fn packet_epoch(packet: &Packet) -> u64 {
    match packet {
        Packet::Audio { epoch, .. } | Packet::Ping { epoch, .. } => *epoch,
    }
}

fn fresh(last: Option<u64>, sequence: u64) -> bool {
    last.is_none_or(|last| sequence > last)
}

fn stale() -> Outcome {
    Outcome {
        verdict: Verdict::Stale,
        reset: false,
        transition: None,
        mute: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(epoch: u64, sequence: u64) -> Packet {
        Packet::Audio {
            epoch,
            sequence,
            rate: 48_000,
            samples: vec![0.0],
        }
    }

    fn ping(epoch: u64, sequence: u64, muted: bool) -> Packet {
        Packet::Ping {
            epoch,
            sequence,
            muted,
            seat: None,
        }
    }

    fn timeout() -> Duration {
        Duration::from_millis(PEER_TIMEOUT_MS)
    }

    #[test]
    fn first_accepted_packet_connects() {
        let mut s = Session::default();
        let out = s.apply(&audio(100, 0), Instant::now());
        assert_eq!(out.verdict, Verdict::Accepted);
        assert_eq!(out.transition, Some(Transition::Connected));
        assert_eq!(s.connection(), Connection::Connected);
    }

    #[test]
    fn timeout_marks_gone_exactly_once() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 0), t0);
        assert_eq!(s.poll(t0 + timeout()), Some(Transition::Gone));
        assert_eq!(s.poll(t0 + timeout() * 2), None);
        assert_eq!(s.connection(), Connection::Gone);
    }

    #[test]
    fn resumed_packets_reconnect() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 0), t0);
        s.poll(t0 + timeout());
        let out = s.apply(&audio(100, 1), t0 + timeout() * 2);
        assert_eq!(out.verdict, Verdict::Accepted);
        assert_eq!(out.transition, Some(Transition::Connected));
        assert_eq!(s.connection(), Connection::Connected);
    }

    #[test]
    fn muted_pings_alone_keep_connection_alive_until_they_stop() {
        let mut s = Session::default();
        let t0 = Instant::now();
        let step = timeout() - Duration::from_millis(1);
        s.apply(&ping(100, 0, true), t0);
        let mut t = t0;
        for seq in 1..=4 {
            let next = t + step;
            assert_eq!(s.poll(next), None);
            assert_eq!(
                s.apply(&ping(100, seq, true), next).verdict,
                Verdict::Accepted
            );
            t = next;
        }
        assert!(s.is_muted());
        assert_eq!(s.poll(t + timeout() - Duration::from_millis(1)), None);
        assert_eq!(s.poll(t + timeout()), Some(Transition::Gone));
    }

    #[test]
    fn sequence_at_or_below_last_is_stale() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 3), t0);
        assert_eq!(s.apply(&audio(100, 3), t0).verdict, Verdict::Stale);
        assert_eq!(s.apply(&audio(100, 2), t0).verdict, Verdict::Stale);
        assert_eq!(s.apply(&audio(100, 4), t0).verdict, Verdict::Accepted);
    }

    #[test]
    fn greater_epoch_resets_sequence_and_mute_and_signals_reset() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&ping(100, 0, true), t0);
        s.apply(&audio(100, 5), t0);
        assert!(s.is_muted());
        let out = s.apply(&audio(200, 3), t0);
        assert_eq!(out.verdict, Verdict::Accepted);
        assert!(out.reset);
        assert_eq!(out.mute, Some(false));
        assert!(!s.is_muted());
        assert_eq!(s.apply(&audio(200, 3), t0).verdict, Verdict::Stale);
        assert_eq!(s.apply(&audio(200, 4), t0).verdict, Verdict::Accepted);
    }

    #[test]
    fn restart_via_muted_ping_stays_muted_without_mute_event() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&ping(100, 0, true), t0);
        assert!(s.is_muted());
        let out = s.apply(&ping(200, 0, true), t0);
        assert_eq!(out.verdict, Verdict::Accepted);
        assert!(out.reset);
        assert_eq!(out.mute, None);
        assert!(s.is_muted());
    }

    #[test]
    fn lesser_epoch_dropped_without_state_change() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 5), t0);
        let out = s.apply(&audio(50, 0), t0);
        assert_eq!(out.verdict, Verdict::Stale);
        assert_eq!(out.transition, None);
        assert!(!out.reset);
        assert_eq!(s.apply(&audio(100, 5), t0).verdict, Verdict::Stale);
        assert_eq!(s.apply(&audio(100, 6), t0).verdict, Verdict::Accepted);
    }

    #[test]
    fn delayed_old_epoch_packets_do_not_flap_after_restart() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 0), t0);
        s.apply(&ping(100, 0, true), t0);
        s.apply(&audio(200, 0), t0);
        assert!(!s.is_muted());
        assert_eq!(s.apply(&audio(100, 5), t0).verdict, Verdict::Stale);
        let delayed = s.apply(&ping(100, 9, true), t0);
        assert_eq!(delayed.verdict, Verdict::Stale);
        assert_eq!(delayed.mute, None);
        assert!(!s.is_muted());
        assert_eq!(s.connection(), Connection::Connected);
        assert_eq!(s.apply(&audio(200, 0), t0).verdict, Verdict::Stale);
        assert_eq!(s.apply(&audio(200, 1), t0).verdict, Verdict::Accepted);
    }

    #[test]
    fn gone_adoption_accepts_equal_epoch() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 9), t0);
        s.poll(t0 + timeout());
        assert_eq!(s.connection(), Connection::Gone);
        let t = t0 + timeout() * 2;
        let out = s.apply(&audio(100, 2), t);
        assert_eq!(out.verdict, Verdict::Accepted);
        assert!(out.reset);
        assert_eq!(out.transition, Some(Transition::Connected));
        assert_eq!(s.apply(&audio(100, 2), t).verdict, Verdict::Stale);
        assert_eq!(s.apply(&audio(100, 3), t).verdict, Verdict::Accepted);
    }

    #[test]
    fn gone_adoption_accepts_lower_epoch() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 9), t0);
        s.poll(t0 + timeout());
        let t = t0 + timeout() * 2;
        let out = s.apply(&audio(50, 4), t);
        assert_eq!(out.verdict, Verdict::Accepted);
        assert!(out.reset);
        assert_eq!(out.transition, Some(Transition::Connected));
        assert_eq!(s.connection(), Connection::Connected);
        assert_eq!(s.apply(&audio(50, 4), t).verdict, Verdict::Stale);
        assert_eq!(s.apply(&audio(50, 5), t).verdict, Verdict::Accepted);
    }

    #[test]
    fn sequence_freshness_is_per_type() {
        let t0 = Instant::now();
        let mut s = Session::default();
        s.apply(&audio(100, 5), t0);
        assert_eq!(s.apply(&ping(100, 0, false), t0).verdict, Verdict::Accepted);

        let mut s2 = Session::default();
        s2.apply(&ping(100, 5, false), t0);
        assert_eq!(s2.apply(&audio(100, 0), t0).verdict, Verdict::Accepted);
    }

    #[test]
    fn mute_updates_only_from_current_epoch_fresher_ping() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&ping(100, 5, true), t0);
        assert!(s.is_muted());

        let out = s.apply(&ping(100, 5, false), t0);
        assert_eq!(out.verdict, Verdict::Stale);
        assert_eq!(out.mute, None);
        assert!(s.is_muted());

        let out = s.apply(&ping(50, 9, false), t0);
        assert_eq!(out.verdict, Verdict::Stale);
        assert!(s.is_muted());

        let out = s.apply(&ping(100, 6, false), t0);
        assert_eq!(out.verdict, Verdict::Accepted);
        assert_eq!(out.mute, Some(false));
        assert!(!s.is_muted());
    }

    #[test]
    fn stale_packets_do_not_refresh_liveness() {
        let mut s = Session::default();
        let t0 = Instant::now();
        s.apply(&audio(100, 5), t0);
        s.apply(&audio(100, 5), t0 + timeout() / 2);
        s.apply(&audio(100, 4), t0 + timeout() * 3 / 4);
        assert_eq!(s.poll(t0 + timeout()), Some(Transition::Gone));
    }
}
