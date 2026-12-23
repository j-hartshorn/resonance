use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::tuning::{AUDIO_FRAME_MS, PREBUFFER_MS, samples_at_rate};

const FRAME: u64 = wire_samples(AUDIO_FRAME_MS);
/// Shortest wait before the first packet plays.
const LEAST_DELAY: u64 = wire_samples(30);
/// Delay beyond this is abandoned at once instead of being worn down.
const LONGEST_DELAY: u64 = wire_samples(200);
const LONGEST_CONCEALMENT: u64 = wire_samples(100);
const REVIEW_INTERVAL: Duration = Duration::from_secs(5);
/// Every packet must arrive this early for a whole review before delay is reduced.
const SPARE: i64 = wire_samples(15) as i64;
const SPARE_KEPT: i64 = wire_samples(5) as i64;
const SHORTEN_INTERVAL: Duration = Duration::from_millis(100);
const LEAST_SHORTENING: u64 = wire_samples(5);

const fn wire_samples(ms: u64) -> u64 {
    samples_at_rate(ms, 48_000) as u64
}

type Packet = Arc<[u8]>;

/// The output device's rendered audio and how much it takes at a time.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Output {
    pub(super) queued: u64,
    pub(super) callback: u64,
}

impl Output {
    /// Below this, a missing packet can no longer be waited for.
    fn urgent(self) -> u64 {
        (self.callback.min(LONGEST_DELAY) + FRAME).max(wire_samples(PREBUFFER_MS))
    }

    fn full(self) -> u64 {
        self.urgent() + FRAME
    }

    /// One more than strictly needed, because rendering holds back a partial block.
    pub(super) fn missing_frames(self) -> u64 {
        self.full().saturating_sub(self.queued).div_ceil(FRAME) + 1
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    Wait,
    Play(Packet),
    /// Play both packets with up to this many samples removed.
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
/// Packets are placed by sequence number, because str0m rewrites the timestamp of a late packet
/// that follows a pause. Lengths are in 48 kHz samples.
pub(super) struct JitterBuffer {
    packets: BTreeMap<u64, Packet>,
    state: State,
    next: u64,
    /// Frames invented while nothing had arrived, not yet matched to a gap.
    waited: u64,
    /// Frames to invent without moving on, so that later packets have longer to arrive.
    hold: u64,
    /// Audio invented since a packet was last played.
    invented: u64,
    excess: u64,
    /// Audio to gather before playing after silence, learned from late packets.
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
            invented: 0,
            excess: 0,
            delay: LEAST_DELAY,
            earliest_shortening: now,
            review_ends: now + REVIEW_INTERVAL,
            least_margin: None,
        }
    }

    pub(super) fn insert(&mut self, now: Instant, sequence: u64, packet: Packet, output: Output) {
        let late = sequence < self.next;
        match self.state {
            State::Playing => {
                let ahead = (sequence as i64 - self.next as i64 + self.hold as i64) * FRAME as i64;
                let margin = ahead + output.queued as i64 - output.urgent() as i64;
                if late {
                    self.wait_longer(now, margin.min(0).unsigned_abs(), output);
                } else {
                    self.review(now, margin);
                }
            }
            State::Unused | State::Idle if !late => self.state = State::Filling { since: now },
            _ => {}
        }
        if !late {
            self.packets.insert(sequence, packet);
            self.abandon_stale_audio(output);
        }
    }

    pub(super) fn step(&mut self, now: Instant, output: Output) -> Step {
        if output.queued >= output.full() {
            return Step::Wait;
        }
        match self.state {
            State::Unused => Step::Wait,
            State::Idle => Step::Silence,
            State::Filling { since } => {
                let waited = now.duration_since(since).as_micros() as u64 * 48 / 1_000;
                if waited + output.queued + FRAME >= self.delay {
                    self.start(now);
                    self.play(now, output)
                } else if output.queued > 0 {
                    Step::Silence
                } else {
                    Step::Wait
                }
            }
            State::Playing => self.play(now, output),
        }
    }

    pub(super) fn shortened(&mut self, now: Instant, samples: u64) {
        self.excess = self.excess.saturating_sub(samples);
        self.set_delay(self.delay.saturating_sub(samples));
        self.earliest_shortening = now + SHORTEN_INTERVAL;
        self.restart_review(now);
    }

    /// Roughly how long audio received now would take to reach the output device.
    pub(super) fn backlog(&self, output: Output) -> Duration {
        Duration::from_micros((self.received() + output.queued) * 1_000 / 48)
    }

    fn received(&self) -> u64 {
        match (
            self.packets.first_key_value(),
            self.packets.last_key_value(),
        ) {
            (Some((first, _)), Some((last, _))) => (last - first + 1) * FRAME,
            _ => 0,
        }
    }

    fn start(&mut self, now: Instant) {
        self.state = State::Playing;
        self.waited = 0;
        self.hold = 0;
        self.stop_shortening(now);
        if let Some((&first, _)) = self.packets.first_key_value() {
            self.next = first;
        }
    }

    fn play(&mut self, now: Instant, output: Output) -> Step {
        if self.hold > 0 {
            self.hold -= 1;
            return self.invent();
        }
        let Some((&first, _)) = self.packets.first_key_value() else {
            if output.queued >= output.urgent() {
                return Step::Wait;
            }
            self.waited += 1;
            let step = self.invent();
            if step == Step::FadeOut {
                self.state = State::Idle;
            }
            return step;
        };
        let covered = (first - self.next).min(self.waited);
        self.next += covered;
        self.waited = 0;
        if (first - self.next) * FRAME > LONGEST_CONCEALMENT {
            self.next = first;
        }
        if self.next == first {
            return self.play_next(now);
        }
        if output.queued >= output.urgent() {
            return Step::Wait;
        }
        self.next += 1;
        self.invent()
    }

    fn play_next(&mut self, now: Instant) -> Step {
        let packet = self.packets.remove(&self.next).expect("a packet is due");
        self.next += 1;
        self.invented = 0;
        if self.excess >= LEAST_SHORTENING
            && now >= self.earliest_shortening
            && let Some(second) = self.packets.remove(&self.next)
        {
            self.next += 1;
            return Step::Shorten(packet, second, self.excess);
        }
        Step::Play(packet)
    }

    fn invent(&mut self) -> Step {
        self.invented += FRAME;
        match self.invented.cmp(&LONGEST_CONCEALMENT) {
            std::cmp::Ordering::Less => Step::Conceal,
            std::cmp::Ordering::Equal => Step::FadeOut,
            std::cmp::Ordering::Greater => Step::Silence,
        }
    }

    fn wait_longer(&mut self, now: Instant, late_by: u64, output: Output) {
        self.stop_shortening(now);
        let hold = late_by.div_ceil(FRAME).max(1);
        let delay = self.received() + output.queued + (self.hold + hold) * FRAME;
        if delay <= LONGEST_DELAY {
            self.hold += hold;
            self.set_delay(delay);
        }
    }

    fn abandon_stale_audio(&mut self, output: Output) {
        if self.received() + output.queued <= LONGEST_DELAY + output.full() {
            return;
        }
        let Some((&last, _)) = self.packets.last_key_value() else {
            return;
        };
        let kept = self
            .delay
            .saturating_sub(output.queued)
            .div_ceil(FRAME)
            .max(1);
        self.next = last + 1 - kept;
        self.packets = self.packets.split_off(&self.next);
        self.waited = 0;
        self.hold = 0;
        self.excess = 0;
    }

    fn review(&mut self, now: Instant, margin: i64) {
        if self.excess >= LEAST_SHORTENING {
            if margin < SPARE_KEPT {
                self.stop_shortening(now);
            }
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

    fn stop_shortening(&mut self, now: Instant) {
        self.excess = 0;
        self.restart_review(now);
    }

    fn restart_review(&mut self, now: Instant) {
        self.review_ends = now + REVIEW_INTERVAL;
        self.least_margin = None;
    }

    fn set_delay(&mut self, delay: u64) {
        self.delay = delay.clamp(LEAST_DELAY, LONGEST_DELAY);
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
        learned_delay: u64,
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

    /// Sends a packet every 10 ms. `arrival` maps a packet to its delay in milliseconds, or to
    /// nothing when it is lost.
    fn call(packets: u64, arrival: impl Fn(u64) -> Option<u64>) -> Heard {
        call_with_callback(packets, FRAME, arrival)
    }

    fn call_with_callback(
        packets: u64,
        callback: u64,
        arrival: impl Fn(u64) -> Option<u64>,
    ) -> Heard {
        let start = Instant::now();
        let mut arrivals: Vec<(u64, u64)> = (0..packets)
            .filter_map(|index| Some((index * 10 + arrival(index)?, index)))
            .collect();
        arrivals.sort_unstable();
        let mut arrivals = arrivals.into_iter().peekable();
        let mut buffer = JitterBuffer::new(start);
        let mut heard = Heard::default();
        let mut output = Output {
            queued: 0,
            callback,
        };
        let mut started = false;
        let mut elapsed = 0;
        for ms in 0..packets * 10 + 1_000 {
            let now = start + Duration::from_millis(ms);
            while let Some((_, index)) = arrivals.next_if(|(at, _)| *at <= ms) {
                buffer.insert(now, index, Arc::from(index.to_be_bytes()), output);
            }
            if ms % 5 == 0 {
                loop {
                    output.queued += match buffer.step(now, output) {
                        Step::Wait => break,
                        Step::Play(packet) => {
                            heard.note(&packet, ms, output.queued);
                            FRAME
                        }
                        Step::Shorten(first, second, excess) => {
                            let removed = excess.min(8 * MS);
                            buffer.shortened(now, removed);
                            heard.note(&first, ms, output.queued);
                            heard.note(&second, ms, output.queued + FRAME - removed);
                            2 * FRAME - removed
                        }
                        Step::Conceal | Step::FadeOut => {
                            heard.concealed += 1;
                            FRAME
                        }
                        Step::Silence => FRAME,
                    };
                }
            }
            started |= output.queued >= wire_samples(PREBUFFER_MS);
            elapsed += MS;
            if elapsed >= callback {
                elapsed -= callback;
                if started {
                    heard.dry += usize::from(output.queued < callback);
                    output.queued = output.queued.saturating_sub(callback);
                }
            }
        }
        heard.learned_delay = buffer.delay;
        heard
    }

    impl Heard {
        fn note(&mut self, packet: &Packet, ms: u64, queued: u64) {
            let index = u64::from_be_bytes(packet[..].try_into().unwrap());
            self.played.push(index);
            self.delays.push((ms, ms + queued / MS - index * 10));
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
    fn different_clock_speeds_never_build_up_delay_or_damage() {
        let packets = 20 * 60 * 100;
        let drift = |index: u64| index * 360 / packets;
        let slower = call(packets, |index| Some(20 + drift(index)));
        let faster = call(packets, |index| Some(380 - drift(index)));

        for (heard, arrival) in [(slower, 380), (faster, 20)] {
            assert!(heard.missing(packets) <= 2);
            assert_eq!(heard.dry, 0);
            assert!(heard.delay_at(packets * 10) <= arrival + 60);
        }
    }

    #[test]
    fn a_slow_clock_does_not_use_up_the_room_to_adapt() {
        let packets = 20 * 60 * 100;
        for late in [0, 25] {
            let heard = call(packets, |index| {
                let reordered = if index % 7 == 3 { late } else { 0 };
                Some(20 + index * 360 / packets + reordered)
            });

            assert!(heard.learned_delay <= wire_samples(80));
            assert!(heard.missing(packets) <= 100, "{}", heard.missing(packets));
        }
    }

    #[test]
    fn large_device_callbacks_are_always_filled() {
        for callback in [512, 1_024, 1_115, 2_048, 2_230] {
            let heard = call_with_callback(1_000, callback, |index| {
                (index % 50 != 7).then(|| 20 + scattered(index, 10))
            });

            assert_eq!(heard.dry, 0, "{callback}-sample callbacks ran dry");
            assert!(heard.missing(1_000) <= 25);
        }
    }

    #[test]
    fn losing_an_early_packet_does_not_delay_the_start() {
        let heard = call(200, |index| (index != 2).then_some(20));

        assert_eq!(heard.missing(200), 1);
        assert!(heard.delay_at(100) <= 20 + 50);
    }

    #[test]
    fn a_late_packet_restarts_the_review_that_would_reduce_delay() {
        let start = Instant::now();
        let mut buffer = playing(start);
        let early = Output {
            queued: wire_samples(100),
            callback: 0,
        };
        let almost = start + REVIEW_INTERVAL - Duration::from_millis(1);
        buffer.insert(almost, 1, Arc::from([1]), early);
        buffer.insert(almost, 0, Arc::from([0]), Output::default());

        buffer.insert(start + REVIEW_INTERVAL, 2, Arc::from([2]), early);

        assert_eq!(buffer.excess, 0);
    }

    #[test]
    fn shortening_stops_when_packets_stop_arriving_early() {
        let start = Instant::now();
        let mut buffer = playing(start);
        buffer.excess = wire_samples(50);

        buffer.insert(start, 1, Arc::from([1]), Output::default());

        assert_eq!(buffer.excess, 0);
    }

    #[test]
    fn invented_audio_always_fades_out_after_a_tenth_of_a_second() {
        let start = Instant::now();
        let mut buffer = playing(start);
        buffer.wait_longer(start, wire_samples(150), Output::default());
        buffer.insert(start, 1, Arc::from([1]), Output::default());

        let steps: Vec<_> = (0..16)
            .map(|_| buffer.step(start, Output::default()))
            .collect();

        assert!(steps[..9].iter().all(|step| *step == Step::Conceal));
        assert_eq!(steps[9], Step::FadeOut);
        assert!(steps[10..15].iter().all(|step| *step == Step::Silence));
        assert_eq!(steps[15], Step::Play(Arc::from([1])));
    }

    fn playing(start: Instant) -> JitterBuffer {
        let mut buffer = JitterBuffer::new(start);
        buffer.insert(start, 0, Arc::from([0]), Output::default());
        let ready = Output {
            queued: wire_samples(20),
            callback: 0,
        };
        assert_eq!(buffer.step(start, ready), Step::Play(Arc::from([0])));
        buffer
    }

    #[test]
    fn a_mute_is_silent_and_speech_resumes_promptly() {
        let start = Instant::now();
        let mut buffer = playing(start);
        for _ in 0..9 {
            assert_eq!(buffer.step(start, Output::default()), Step::Conceal);
        }
        assert_eq!(buffer.step(start, Output::default()), Step::FadeOut);
        assert_eq!(buffer.step(start, Output::default()), Step::Silence);

        let quiet = Output {
            queued: wire_samples(20),
            callback: 0,
        };
        buffer.insert(start, 1, Arc::from([1]), quiet);
        assert_eq!(buffer.step(start, quiet), Step::Play(Arc::from([1])));
    }

    #[test]
    fn nothing_is_played_before_the_first_packet() {
        let now = Instant::now();
        assert_eq!(
            JitterBuffer::new(now).step(now, Output::default()),
            Step::Wait
        );
    }
}
