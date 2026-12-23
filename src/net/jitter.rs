use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::tuning::{AUDIO_FRAME_MS, PREBUFFER_MS, samples_at_rate};

const WIRE_RATE: u32 = 48_000;
const FRAME: u64 = wire_samples(AUDIO_FRAME_MS);
/// Rendered audio kept queued for the output device.
const RENDERED: u64 = wire_samples(PREBUFFER_MS);
/// Rendered audio left when a missing packet can no longer be waited for.
const URGENT: u64 = wire_samples(20);
/// Longest stretch of invented audio before falling silent.
const LONGEST_CONCEALMENT: u64 = wire_samples(100);
/// Delay beyond this is abandoned at once instead of being worn down.
const LONGEST_DELAY: u64 = wire_samples(200);
const REVIEW_INTERVAL: Duration = Duration::from_secs(5);
/// Every packet must arrive this early for a whole review before delay is reduced.
const SPARE: i64 = wire_samples(15) as i64;
const SPARE_KEPT: i64 = wire_samples(5) as i64;
const SHORTEN_INTERVAL: Duration = Duration::from_millis(100);
const LEAST_SHORTENING: u64 = wire_samples(5);

const fn wire_samples(ms: u64) -> u64 {
    samples_at_rate(ms, WIRE_RATE) as u64
}

type Packet = Arc<[u8]>;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    Wait,
    Play(Packet),
    /// Play both packets with up to `excess` samples removed.
    Shorten(Packet, Packet, u64),
    Conceal,
    FadeOut,
    Silence,
}

#[derive(Clone, Copy)]
enum State {
    Unused,
    Idle,
    Filling { since: Instant },
    Playing,
}

/// Orders received packets and decides what is played each time the output needs audio.
///
/// Times and lengths are in 48 kHz samples.
pub(super) struct JitterBuffer {
    packets: BTreeMap<u64, Packet>,
    state: State,
    next: u64,
    /// Audio invented while nothing had arrived, not yet matched to a gap or counted as delay.
    waited: u64,
    /// Audio to invent without moving on, so that later packets have longer to arrive.
    hold: u64,
    excess: u64,
    delay: u64,
    earliest_shortening: Instant,
    review_ends: Instant,
    least_margin: Option<i64>,
}

impl JitterBuffer {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            packets: BTreeMap::new(),
            state: State::Unused,
            next: 0,
            waited: 0,
            hold: 0,
            excess: 0,
            delay: RENDERED,
            earliest_shortening: now,
            review_ends: now + REVIEW_INTERVAL,
            least_margin: None,
        }
    }

    pub(super) fn insert(&mut self, now: Instant, time: u64, packet: Packet, rendered: u64) {
        match self.state {
            State::Unused => self.state = State::Filling { since: now },
            State::Idle if time >= self.next => self.state = State::Filling { since: now },
            State::Filling { .. } if time >= self.next => {}
            State::Playing => {
                let margin =
                    time as i64 - self.next as i64 + (rendered + self.hold) as i64 - URGENT as i64;
                if time < self.next {
                    self.wait_longer(margin.min(0).unsigned_abs());
                    return;
                }
                self.review(now, margin);
            }
            State::Idle | State::Filling { .. } => return,
        }
        self.packets.insert(time, packet);
        self.abandon_stale_audio(rendered);
    }

    pub(super) fn step(&mut self, now: Instant, rendered: u64) -> Step {
        if rendered >= RENDERED {
            return Step::Wait;
        }
        match self.state {
            State::Unused => Step::Wait,
            State::Idle => Step::Silence,
            State::Filling { since } => {
                let waited = now.duration_since(since).as_micros() as u64 * 48 / 1_000;
                if waited + rendered + FRAME >= self.delay {
                    self.start(now);
                    self.play(now, rendered)
                } else if rendered > 0 {
                    Step::Silence
                } else {
                    Step::Wait
                }
            }
            State::Playing => self.play(now, rendered),
        }
    }

    pub(super) fn played(&mut self, samples: u64) {
        self.next += samples;
    }

    pub(super) fn shortened(&mut self, now: Instant, samples: u64) {
        self.excess = self.excess.saturating_sub(samples);
        self.set_delay(self.delay.saturating_sub(samples));
        self.earliest_shortening = now + SHORTEN_INTERVAL;
        self.restart_review(now);
    }

    pub(super) fn waiting(&self, rendered: u64) -> Duration {
        let received = match (
            self.packets.first_key_value(),
            self.packets.last_key_value(),
        ) {
            (Some((first, _)), Some((last, _))) => last + FRAME - first,
            _ => 0,
        };
        Duration::from_micros((received + rendered) * 1_000 / 48)
    }

    fn start(&mut self, now: Instant) {
        self.state = State::Playing;
        self.waited = 0;
        self.hold = 0;
        self.excess = 0;
        self.restart_review(now);
        if let Some((&first, _)) = self.packets.first_key_value() {
            self.next = first;
        }
    }

    fn play(&mut self, now: Instant, rendered: u64) -> Step {
        if self.hold > 0 {
            self.hold = self.hold.saturating_sub(FRAME);
            return Step::Conceal;
        }
        let Some((&first, _)) = self.packets.first_key_value() else {
            return self.await_packet(rendered);
        };
        let gap = first - self.next;
        let covered = gap.min(self.waited);
        self.next += covered;
        self.set_delay(self.delay + self.waited - covered);
        self.waited = 0;
        if self.next == first {
            return self.play_first(now);
        }
        if gap > LONGEST_CONCEALMENT {
            self.next = first;
            return self.play_first(now);
        }
        if rendered >= URGENT {
            return Step::Wait;
        }
        self.next = first.min(self.next + FRAME);
        Step::Conceal
    }

    fn play_first(&mut self, now: Instant) -> Step {
        let (time, packet) = self.packets.pop_first().expect("a packet is due");
        if self.excess >= LEAST_SHORTENING
            && now >= self.earliest_shortening
            && let Some(second) = self.packets.remove(&(time + FRAME))
        {
            return Step::Shorten(packet, second, self.excess);
        }
        Step::Play(packet)
    }

    fn await_packet(&mut self, rendered: u64) -> Step {
        if rendered >= URGENT {
            return Step::Wait;
        }
        self.waited += FRAME;
        if self.waited < LONGEST_CONCEALMENT {
            Step::Conceal
        } else {
            self.state = State::Idle;
            Step::FadeOut
        }
    }

    fn wait_longer(&mut self, late_by: u64) {
        let hold = late_by.max(1).next_multiple_of(FRAME);
        if self.delay + hold <= LONGEST_DELAY {
            self.hold += hold;
            self.excess = 0;
            self.set_delay(self.delay + hold);
        }
    }

    fn abandon_stale_audio(&mut self, rendered: u64) {
        let Some((&last, _)) = self.packets.last_key_value() else {
            return;
        };
        let first = *self.packets.first_key_value().expect("not empty").0;
        let start = match self.state {
            State::Playing => self.next,
            _ => first,
        };
        if last + FRAME - start + rendered <= LONGEST_DELAY + RENDERED {
            return;
        }
        let kept = self.delay.saturating_sub(rendered).max(FRAME);
        self.next = (last + FRAME).saturating_sub(kept).max(start);
        self.packets = self.packets.split_off(&self.next);
        self.waited = 0;
        self.hold = 0;
        self.excess = 0;
    }

    fn review(&mut self, now: Instant, margin: i64) {
        if self.excess >= LEAST_SHORTENING {
            return;
        }
        let least = self.least_margin.map_or(margin, |least| least.min(margin));
        self.least_margin = Some(least);
        if now >= self.review_ends {
            if least >= SPARE {
                self.excess = (least - SPARE_KEPT) as u64;
            }
            self.restart_review(now);
        }
    }

    fn restart_review(&mut self, now: Instant) {
        self.review_ends = now + REVIEW_INTERVAL;
        self.least_margin = None;
    }

    fn set_delay(&mut self, delay: u64) {
        self.delay = delay.clamp(RENDERED, LONGEST_DELAY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 48;

    #[derive(Default, Debug)]
    struct Heard {
        played: Vec<u64>,
        concealed: usize,
        dry: usize,
        delays: Vec<(u64, u64)>,
    }

    impl Heard {
        fn delay_at(&self, ms: u64) -> u64 {
            self.delays
                .iter()
                .rfind(|(at, _)| *at <= ms)
                .expect("something played")
                .1
        }

        fn missing(&self, sent: u64) -> usize {
            sent as usize - self.played.len()
        }
    }

    /// Sends a packet every 10 ms and plays 10 ms at a time. `arrival` maps a packet to its
    /// delay in milliseconds, or to nothing when it is lost.
    fn call(packets: u64, arrival: impl Fn(u64) -> Option<u64>) -> Heard {
        let start = Instant::now();
        let mut arrivals: Vec<(u64, u64)> = (0..packets)
            .filter_map(|index| Some((index * 10 + arrival(index)?, index)))
            .collect();
        arrivals.sort_unstable();
        let mut arrivals = arrivals.into_iter().peekable();
        let mut buffer = JitterBuffer::new(start);
        let mut heard = Heard::default();
        let mut rendered = 0;
        let mut listening = false;
        for ms in 0..packets * 10 + 1_000 {
            let now = start + Duration::from_millis(ms);
            while let Some((_, index)) = arrivals.next_if(|(at, _)| *at <= ms) {
                let packet = Arc::from(index.to_be_bytes());
                buffer.insert(now, index * FRAME, packet, rendered);
            }
            if ms % 5 == 0 {
                loop {
                    let added = match buffer.step(now, rendered) {
                        Step::Wait => break,
                        Step::Play(packet) => {
                            buffer.played(FRAME);
                            heard.note(&packet, ms, rendered);
                            FRAME
                        }
                        Step::Shorten(first, second, excess) => {
                            let removed = excess.min(8 * MS);
                            buffer.played(2 * FRAME);
                            buffer.shortened(now, removed);
                            heard.note(&first, ms, rendered);
                            heard.note(&second, ms, rendered + FRAME - removed);
                            2 * FRAME - removed
                        }
                        Step::Conceal | Step::FadeOut => {
                            heard.concealed += 1;
                            FRAME
                        }
                        Step::Silence => FRAME,
                    };
                    rendered += added;
                }
            }
            listening |= rendered >= RENDERED;
            if listening && ms % 10 == 0 {
                heard.dry += usize::from(rendered < FRAME);
                rendered = rendered.saturating_sub(FRAME);
            }
        }
        heard
    }

    impl Heard {
        fn note(&mut self, packet: &Packet, ms: u64, rendered: u64) {
            let index = u64::from_be_bytes(packet[..].try_into().unwrap());
            self.played.push(index);
            self.delays.push((ms, ms + rendered / MS - index * 10));
        }
    }

    fn scattered(index: u64, range: u64) -> u64 {
        let mut value = index.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5bd1_e995;
        value ^= value >> 31;
        value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        (value >> 33) % range
    }

    #[test]
    fn a_steady_network_plays_everything_with_only_the_usual_delay() {
        let heard = call(1_000, |_| Some(20));

        assert_eq!(heard.played, (0..1_000).collect::<Vec<_>>());
        assert_eq!(heard.dry, 0);
        let extra = heard.delay_at(9_000) - 20;
        assert!((20..=40).contains(&extra), "extra delay was {extra} ms");
    }

    #[test]
    fn a_lost_packet_is_concealed_without_adding_delay() {
        let heard = call(1_000, |index| (index != 500).then_some(20));

        assert_eq!(heard.missing(1_000), 1);
        assert_eq!(heard.delay_at(4_900), heard.delay_at(5_200));
        assert_eq!(heard.dry, 0);
    }

    #[test]
    fn reordered_packets_are_played_in_order() {
        let heard = call(1_000, |index| Some(if index % 7 == 3 { 35 } else { 20 }));

        assert!(heard.played.is_sorted());
        assert!(
            heard.missing(1_000) <= 2,
            "{} missing",
            heard.missing(1_000)
        );
        assert_eq!(heard.dry, 0);
    }

    #[test]
    fn uneven_arrival_is_absorbed_after_a_short_adjustment() {
        let heard = call(3_000, |index| Some(25 + scattered(index, 31)));

        assert!(heard.played.is_sorted());
        assert!(
            heard.missing(3_000) < 30,
            "{} missing",
            heard.missing(3_000)
        );
        assert_eq!(heard.dry, 0);
        let delay = heard.delay_at(29_000);
        assert!(delay <= 55 + 45, "delay was {delay} ms");
    }

    #[test]
    fn random_loss_costs_only_the_lost_packets() {
        let lost = |index| scattered(index, 100) < 5;
        let heard = call(3_000, |index| (!lost(index)).then_some(40));

        let expected = (0..3_000).filter(|&index| lost(index)).count();
        assert_eq!(heard.missing(3_000), expected);
        assert!(heard.delay_at(29_000) <= 40 + 40);
        assert_eq!(heard.dry, 0);
    }

    #[test]
    fn delay_returns_to_normal_after_a_stall_that_delivers_everything_late() {
        for stall in [60_u64, 150, 3_000] {
            let stalled = 5_000..5_000 + stall;
            let heard = call(3_000, |index| {
                let sent = index * 10;
                Some(
                    20 + if stalled.contains(&sent) {
                        stalled.end - sent
                    } else {
                        0
                    },
                )
            });

            let before = heard.delay_at(4_900);
            let after = heard.delay_at(20_000);
            assert!(
                after <= before + 15,
                "{stall} ms stall: delay went from {before} to {after} ms"
            );
            assert!(heard.delays.iter().all(|&(_, delay)| delay <= 20 + 250));
        }
    }

    #[test]
    fn delay_is_unchanged_by_an_outage_that_loses_everything() {
        let heard = call(2_000, |index| (!(500..800).contains(&index)).then_some(20));

        assert_eq!(heard.missing(2_000), 300);
        assert!(heard.delay_at(9_000) <= heard.delay_at(4_900) + 10);
    }

    #[test]
    fn a_lasting_change_in_network_delay_is_followed_both_ways() {
        let slower = call(3_000, |index| Some(if index < 1_000 { 20 } else { 80 }));
        assert!(slower.missing(3_000) <= 7);
        assert!(slower.delay_at(29_000) <= 80 + 50);

        let faster = call(3_000, |index| Some(if index < 1_000 { 80 } else { 20 }));
        assert_eq!(faster.missing(3_000), 0);
        assert!(faster.delay_at(29_000) <= 20 + 50);
    }

    #[test]
    fn a_mute_is_silent_and_speech_resumes_promptly() {
        let start = Instant::now();
        let mut buffer = JitterBuffer::new(start);
        buffer.insert(start, 0, Arc::from([1]), 0);
        let playing = start + Duration::from_millis(30);
        assert_eq!(buffer.step(playing, 0), Step::Play(Arc::from([1])));
        buffer.played(FRAME);

        for _ in 0..9 {
            assert_eq!(buffer.step(playing, 0), Step::Conceal);
        }
        assert_eq!(buffer.step(playing, 0), Step::FadeOut);
        assert_eq!(buffer.step(playing, 0), Step::Silence);

        buffer.insert(playing, FRAME, Arc::from([2]), URGENT);
        assert_eq!(buffer.step(playing, URGENT), Step::Play(Arc::from([2])));
    }

    #[test]
    fn nothing_is_played_before_the_first_packet() {
        let now = Instant::now();
        assert_eq!(JitterBuffer::new(now).step(now, 0), Step::Wait);
    }
}
