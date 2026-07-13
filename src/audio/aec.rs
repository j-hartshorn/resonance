use std::collections::VecDeque;
use std::time::{Duration, Instant};

use sonora::config::{EchoCanceller, MaxProcessingRate, Pipeline};
use sonora::{AudioProcessing, Config, StreamConfig};

use super::batch::BatchMeta;

pub struct Processor {
    apm: AudioProcessing,
    render_frame_len: usize,
    render_channels: usize,
}

impl Processor {
    pub fn new(capture_rate: u32, render_rate: u32, render_channels: u16) -> Processor {
        let config = Config {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                multi_channel_render: render_channels > 1,
                ..Pipeline::default()
            },
            echo_canceller: Some(EchoCanceller {
                enforce_high_pass_filtering: false,
                ..EchoCanceller::default()
            }),
            ..Config::default()
        };
        let apm = AudioProcessing::builder()
            .config(config)
            .capture_config(StreamConfig::new(capture_rate, 1))
            .render_config(StreamConfig::new(render_rate, render_channels))
            .build();
        Processor {
            apm,
            render_frame_len: render_rate as usize / 100,
            render_channels: render_channels as usize,
        }
    }

    pub fn set_stream_delay(&mut self, delay: Duration) {
        let ms = ((delay.as_micros() + 500) / 1000).min(500) as i32;
        let _ = self.apm.set_stream_delay_ms(ms);
    }

    pub fn feed_render(&mut self, channels: &[&[f32]]) {
        let mut scratch: Vec<Vec<f32>> =
            vec![vec![0.0; self.render_frame_len]; self.render_channels];
        let mut dest: Vec<&mut [f32]> = scratch.iter_mut().map(|c| c.as_mut_slice()).collect();
        self.apm
            .process_render_f32(channels, &mut dest)
            .expect("render frame must match the configured 10 ms shape");
    }

    pub fn process_capture(&mut self, frame: &[f32], out: &mut [f32]) {
        let src = [frame];
        let mut dest = [out];
        self.apm
            .process_capture_f32(&src, &mut dest)
            .expect("capture frame must match the configured 10 ms shape");
    }
}

struct Staged {
    meta: BatchMeta,
    offset: usize,
    len: usize,
}

const REFERENCE_BACKLOG_FRAMES: usize = 4;

pub struct Session {
    processor: Processor,
    capture_rate: u32,
    render_rate: u32,
    render_channels: u16,
    capture_frame_len: usize,
    render_frame_len: usize,
    staging: Vec<f32>,
    records: VecDeque<Staged>,
    reference: Vec<[f32; 2]>,
    reference_records: VecDeque<Staged>,
    bypass: bool,
    scratch_left: Vec<f32>,
    scratch_right: Vec<f32>,
    #[cfg(test)]
    last_delay: Option<Duration>,
    #[cfg(test)]
    processed_frames: usize,
}

impl Session {
    pub fn silence(capture_rate: u32) -> Session {
        Session::new(capture_rate, capture_rate, 1)
    }

    pub fn playback(capture_rate: u32, render_rate: u32, render_channels: u16) -> Session {
        Session::new(capture_rate, render_rate, render_channels)
    }

    fn new(capture_rate: u32, render_rate: u32, render_channels: u16) -> Session {
        let render_frame_len = render_rate as usize / 100;
        Session {
            processor: Processor::new(capture_rate, render_rate, render_channels),
            capture_rate,
            render_rate,
            render_channels,
            capture_frame_len: capture_rate as usize / 100,
            render_frame_len,
            staging: Vec::new(),
            records: VecDeque::new(),
            reference: Vec::new(),
            reference_records: VecDeque::new(),
            bypass: false,
            scratch_left: vec![0.0; render_frame_len],
            scratch_right: vec![0.0; render_frame_len],
            #[cfg(test)]
            last_delay: None,
            #[cfg(test)]
            processed_frames: 0,
        }
    }

    pub fn push_capture(
        &mut self,
        chunk: &[f32],
        attribution: Option<(&BatchMeta, usize)>,
        out: &mut Vec<f32>,
    ) {
        match attribution {
            Some((meta, offset)) if !meta.discontinuity => {
                self.records.push_back(Staged {
                    meta: *meta,
                    offset,
                    len: chunk.len(),
                });
                self.staging.extend_from_slice(chunk);
                self.process_ready(out);
            }
            _ => {
                self.reset();
                out.extend_from_slice(chunk);
            }
        }
    }

    pub fn push_reference(
        &mut self,
        frames: &[[f32; 2]],
        attribution: Option<(&BatchMeta, usize)>,
    ) -> bool {
        match attribution {
            Some((meta, offset)) if !meta.discontinuity => {
                self.bypass = false;
                self.reference_records.push_back(Staged {
                    meta: *meta,
                    offset,
                    len: frames.len(),
                });
                self.reference.extend_from_slice(frames);
                let faulted =
                    self.reference.len() > REFERENCE_BACKLOG_FRAMES * self.render_frame_len;
                if faulted {
                    self.reference_fault();
                }
                faulted
            }
            _ => {
                self.reference_fault();
                true
            }
        }
    }

    fn reference_fault(&mut self) {
        self.reset();
        self.reference.clear();
        self.reference_records.clear();
        self.bypass = true;
    }

    fn process_ready(&mut self, out: &mut Vec<f32>) {
        let n = self.capture_frame_len;
        while self.staging.len() >= n {
            if self.bypass {
                out.extend_from_slice(&self.staging[..n]);
                self.consume(n);
                continue;
            }
            let now = Instant::now();
            let render_term = self.feed_reference_frame(now);
            let capture_term = self.capture_delay(now);
            let delay_ns = render_term + capture_term.as_nanos() as i128;
            let delay = Duration::from_nanos(delay_ns.max(0) as u64);
            self.processor.set_stream_delay(delay);
            #[cfg(test)]
            {
                self.last_delay = Some(delay);
                self.processed_frames += 1;
            }

            let start = out.len();
            out.resize(start + n, 0.0);
            self.processor
                .process_capture(&self.staging[..n], &mut out[start..start + n]);
            self.consume(n);
        }
    }

    fn feed_reference_frame(&mut self, now: Instant) -> i128 {
        let n = self.render_frame_len;
        let available = self.reference.len().min(n);
        let render_term = if available == 0 {
            0
        } else {
            let front = self
                .reference_records
                .front()
                .expect("records cover the reference staging");
            let first_sample = front.meta.instant + sample_offset(front.offset, self.render_rate);
            let age_ns = signed_since(now, first_sample);
            front.meta.device_latency.as_nanos() as i128 - age_ns
        };
        for i in 0..available {
            self.scratch_left[i] = self.reference[i][0];
            self.scratch_right[i] = self.reference[i][1];
        }
        self.scratch_left[available..n].fill(0.0);
        self.scratch_right[available..n].fill(0.0);
        if available > 0 {
            self.reference.drain(..available);
            consume_records(&mut self.reference_records, available);
        }
        if self.render_channels > 1 {
            self.processor
                .feed_render(&[&self.scratch_left, &self.scratch_right]);
        } else {
            self.processor.feed_render(&[&self.scratch_left]);
        }
        render_term
    }

    fn capture_delay(&self, now: Instant) -> Duration {
        let front = self.records.front().expect("a full frame has a record");
        let first_sample = front.meta.instant + sample_offset(front.offset, self.capture_rate);
        front.meta.device_latency + now.saturating_duration_since(first_sample)
    }

    fn consume(&mut self, n: usize) {
        self.staging.drain(..n);
        consume_records(&mut self.records, n);
    }

    fn reset(&mut self) {
        self.processor = Processor::new(self.capture_rate, self.render_rate, self.render_channels);
        self.staging.clear();
        self.records.clear();
    }

    #[cfg(test)]
    pub fn last_delay(&self) -> Option<Duration> {
        self.last_delay
    }

    #[cfg(test)]
    pub fn processed_frames(&self) -> usize {
        self.processed_frames
    }

    #[cfg(test)]
    pub fn staged_reference_len(&self) -> usize {
        self.reference.len()
    }
}

fn consume_records(records: &mut VecDeque<Staged>, mut n: usize) {
    while n > 0 {
        let front = records.front_mut().expect("records cover staging");
        if front.len <= n {
            n -= front.len;
            records.pop_front();
        } else {
            front.len -= n;
            front.offset += n;
            n = 0;
        }
    }
}

fn sample_offset(samples: usize, rate: u32) -> Duration {
    Duration::from_nanos(samples as u64 * 1_000_000_000 / rate as u64)
}

fn signed_since(now: Instant, earlier: Instant) -> i128 {
    match now.checked_duration_since(earlier) {
        Some(age) => age.as_nanos() as i128,
        None => -(earlier.duration_since(now).as_nanos() as i128),
    }
}

#[cfg(test)]
mod tests {
    use super::{Processor, Session};
    use crate::audio::batch::BatchMeta;
    use std::time::{Duration, Instant};

    const RATE: u32 = 48_000;
    const FRAME: usize = 480;
    // Long enough to outlast AEC3's 2 s stereo-content hysteresis and reconverge after it.
    const FRAMES_FED: usize = 600;
    const TAIL: usize = 20;
    const ECHO_DELAY: usize = FRAME;
    const ECHO_GAIN: f32 = 0.5;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32 / (1u64 << 30) as f32) - 1.0
        }
    }

    fn noise(len: usize) -> Vec<f32> {
        let mut lcg = Lcg(0x2545F4914F6CDD1D);
        (0..len).map(|_| 0.5 * lcg.next()).collect()
    }

    fn tone(freq: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| 0.5 * (std::f32::consts::TAU * freq * i as f32 / RATE as f32).sin())
            .collect()
    }

    fn delayed_echo(reference: &[f32]) -> Vec<f32> {
        let mut capture = vec![0.0f32; reference.len()];
        for n in ECHO_DELAY..reference.len() {
            capture[n] = ECHO_GAIN * reference[n - ECHO_DELAY];
        }
        capture
    }

    fn energy(samples: &[f32]) -> f64 {
        samples.iter().map(|&s| (s as f64) * (s as f64)).sum()
    }

    fn tail_energies(
        processor: &mut Processor,
        reference: impl Fn(usize) -> Vec<Vec<f32>>,
        capture: &[f32],
    ) -> (f64, f64) {
        let mut out = vec![0.0f32; FRAME];
        let mut out_energy = 0.0;
        let mut capture_energy = 0.0;
        for i in 0..FRAMES_FED {
            let render = reference(i);
            let channels: Vec<&[f32]> = render.iter().map(|c| c.as_slice()).collect();
            processor.feed_render(&channels);
            processor.set_stream_delay(Duration::from_millis(10));
            let frame = &capture[i * FRAME..(i + 1) * FRAME];
            processor.process_capture(frame, &mut out);
            if i >= FRAMES_FED - TAIL {
                out_energy += energy(&out);
                capture_energy += energy(frame);
            }
        }
        (out_energy, capture_energy)
    }

    fn meta(instant: Instant, device_latency: Duration, admitted: usize) -> BatchMeta {
        BatchMeta {
            instant,
            device_latency,
            admitted,
            start_total: 0,
            discontinuity: false,
        }
    }

    #[test]
    fn a_partial_frame_is_held_until_completed() {
        let mut session = Session::silence(RATE);
        let mut out = Vec::new();
        let entry = meta(Instant::now(), Duration::ZERO, 513);
        session.push_capture(&vec![0.1f32; 513], Some((&entry, 0)), &mut out);
        assert_eq!(out.len(), 480, "one full frame processes, 33 held");

        let next = meta(Instant::now(), Duration::ZERO, 447);
        session.push_capture(&vec![0.1f32; 447], Some((&next, 0)), &mut out);
        assert_eq!(out.len(), 960, "the remainder completes the next frame");
    }

    #[test]
    fn a_held_remainder_gets_an_offset_adjusted_delay() {
        let mut session = Session::silence(RATE);
        let mut out = Vec::new();
        let t_a = Instant::now() - Duration::from_millis(100);
        let d = Duration::from_millis(30);
        let entry = meta(t_a, d, 513);
        session.push_capture(&vec![0.1f32; 513], Some((&entry, 0)), &mut out);

        let next = meta(Instant::now(), Duration::ZERO, 447);
        let before = Instant::now();
        session.push_capture(&vec![0.1f32; 447], Some((&next, 0)), &mut out);
        let after = Instant::now();

        let first_sample = t_a + Duration::from_millis(10);
        let delay = session.last_delay().unwrap();
        assert!(delay >= d + before.duration_since(first_sample));
        assert!(delay <= d + after.duration_since(first_sample));
    }

    #[test]
    fn a_frame_spanning_batches_attributes_its_first_sample_to_the_older_batch() {
        let mut session = Session::silence(RATE);
        let mut out = Vec::new();
        let t_a = Instant::now() - Duration::from_millis(100);
        let d_a = Duration::from_millis(30);
        let entry_a = meta(t_a, d_a, 100);
        session.push_capture(&vec![0.1f32; 100], Some((&entry_a, 0)), &mut out);
        assert!(out.is_empty(), "100 samples do not fill a frame");

        let t_b = Instant::now();
        let entry_b = meta(t_b, Duration::ZERO, 380);
        let before = Instant::now();
        session.push_capture(&vec![0.1f32; 380], Some((&entry_b, 0)), &mut out);
        let after = Instant::now();

        assert_eq!(out.len(), 480);
        let delay = session.last_delay().unwrap();
        assert!(delay >= d_a + before.duration_since(t_a));
        assert!(delay <= d_a + after.duration_since(t_a));
        assert!(
            delay > after.duration_since(t_b),
            "the newer batch's timestamp must not win"
        );
    }

    #[test]
    fn a_discontinuity_resets_and_passes_samples_through_unprocessed() {
        let mut session = Session::silence(RATE);
        let mut out = Vec::new();
        let entry = meta(Instant::now(), Duration::ZERO, 513);
        session.push_capture(&vec![0.1f32; 513], Some((&entry, 0)), &mut out);
        assert_eq!(out.len(), 480, "33 samples staged before the break");

        let mut flagged = meta(Instant::now(), Duration::ZERO, 100);
        flagged.discontinuity = true;
        let bypass: Vec<f32> = (0..100).map(|i| i as f32 / 100.0).collect();
        let mut bypass_out = Vec::new();
        session.push_capture(&bypass, Some((&flagged, 0)), &mut bypass_out);
        assert_eq!(
            bypass_out, bypass,
            "flagged samples pass through byte-identically"
        );

        let mut resumed = Vec::new();
        let next = meta(Instant::now(), Duration::ZERO, 479);
        session.push_capture(&vec![0.2f32; 479], Some((&next, 0)), &mut resumed);
        assert!(
            resumed.is_empty(),
            "a surviving stale remainder would have completed a frame"
        );

        let last = meta(Instant::now(), Duration::ZERO, 1);
        session.push_capture(&[0.2f32], Some((&last, 0)), &mut resumed);
        assert_eq!(resumed.len(), 480, "processing resumes on clean input");
    }

    #[test]
    fn orphan_chunks_reset_and_pass_through_unprocessed() {
        let mut session = Session::silence(RATE);
        let mut out = Vec::new();
        let orphans: Vec<f32> = (0..50).map(|i| i as f32 / 50.0).collect();
        session.push_capture(&orphans, None, &mut out);
        assert_eq!(out, orphans, "orphans pass through byte-identically");
    }

    #[test]
    fn sample_counts_reconcile_across_many_pushes() {
        let mut session = Session::silence(RATE);
        let mut out = Vec::new();
        let mut pushed = 0;
        for size in [513, 100, 380, 33, 1000, 7] {
            let entry = meta(Instant::now(), Duration::ZERO, size);
            session.push_capture(&vec![0.1f32; size], Some((&entry, 0)), &mut out);
            pushed += size;
        }
        assert_eq!(out.len(), (pushed / 480) * 480);
    }

    #[test]
    fn the_delay_never_goes_below_zero() {
        let mut session = Session::silence(RATE);
        let mut out = Vec::new();
        let future = Instant::now() + Duration::from_millis(50);
        let d = Duration::from_millis(3);
        let entry = meta(future, d, 480);
        session.push_capture(&vec![0.1f32; 480], Some((&entry, 0)), &mut out);
        assert_eq!(
            session.last_delay(),
            Some(d),
            "a not-yet-elapsed timestamp contributes zero age, not underflow"
        );
    }

    #[test]
    fn one_render_frame_is_consumed_per_capture_frame() {
        let mut session = Session::playback(RATE, RATE, 2);
        let entry = meta(Instant::now(), Duration::ZERO, 960);
        session.push_reference(&[[0.1, -0.1]; 960], Some((&entry, 0)));
        assert_eq!(session.staged_reference_len(), 960);

        let mut out = Vec::new();
        for _ in 0..3 {
            let c = meta(Instant::now(), Duration::ZERO, 480);
            session.push_capture(&[0.0; 480], Some((&c, 0)), &mut out);
        }
        assert_eq!(session.staged_reference_len(), 0);
        assert_eq!(out.len(), 1440, "a shortfall frame still processes");
        assert_eq!(session.processed_frames(), 3);
    }

    #[test]
    fn a_synthetic_start_contributes_a_zero_render_term() {
        let mut session = Session::playback(RATE, RATE, 2);
        let mut out = Vec::new();
        let t_c = Instant::now() + Duration::from_millis(50);
        let d_c = Duration::from_millis(7);
        let c = meta(t_c, d_c, 480);
        session.push_capture(&[0.1; 480], Some((&c, 0)), &mut out);
        assert_eq!(
            session.last_delay(),
            Some(d_c),
            "with no staged reference the render term must be zero"
        );
    }

    #[test]
    fn the_combined_delay_sums_both_terms_deterministically() {
        let mut session = Session::playback(RATE, RATE, 2);
        let t_r = Instant::now();
        let t_c = t_r - Duration::from_millis(10);
        let r = meta(t_r, Duration::from_millis(50), 480);
        session.push_reference(&[[0.1, 0.1]; 480], Some((&r, 0)));

        let mut out = Vec::new();
        let c = meta(t_c, Duration::from_millis(10), 480);
        session.push_capture(&[0.1; 480], Some((&c, 0)), &mut out);
        // d_r − (now − t_r) + d_c + (now − t_c) = 50 + 10 + 10 ms, time-independent.
        assert_eq!(session.last_delay(), Some(Duration::from_millis(70)));
    }

    #[test]
    fn offset_adjustments_use_each_sides_own_rate() {
        let mut session = Session::playback(48_000, 44_100, 2);
        let t = Instant::now() - Duration::from_millis(20);
        // Offset 441 is exactly 10 ms at 44.1 kHz; at 48 kHz it would be 9.1875 ms.
        let r = meta(t, Duration::from_millis(50), 882);
        session.push_reference(&[[0.1, 0.1]; 441], Some((&r, 441)));

        let mut out = Vec::new();
        // Offset 480 is exactly 10 ms at 48 kHz; at 44.1 kHz it would be 10.884 ms.
        let c = meta(t, Duration::from_millis(10), 960);
        session.push_capture(&[0.1; 480], Some((&c, 480)), &mut out);
        // Both first samples sit at t + 10 ms, so the ages cancel exactly only
        // when each side's offset is converted at its own rate.
        assert_eq!(session.last_delay(), Some(Duration::from_millis(60)));
    }

    #[test]
    fn a_partial_reference_frame_still_contributes_its_render_term() {
        let mut session = Session::playback(RATE, RATE, 2);
        let t = Instant::now() - Duration::from_millis(20);
        let r = meta(t, Duration::from_millis(50), 100);
        session.push_reference(&[[0.1, 0.1]; 100], Some((&r, 0)));

        let mut out = Vec::new();
        let c = meta(t, Duration::from_millis(10), 480);
        session.push_capture(&[0.1; 480], Some((&c, 0)), &mut out);
        // 100 of 480 reference frames are real; a zero render term would leave
        // only the time-dependent capture term, not the exact 50 + 10 ms sum.
        assert_eq!(session.last_delay(), Some(Duration::from_millis(60)));
        assert_eq!(session.staged_reference_len(), 0);
    }

    #[test]
    fn a_capture_discontinuity_keeps_the_staged_reference() {
        let mut session = Session::playback(RATE, RATE, 2);
        let r = meta(Instant::now(), Duration::ZERO, 480);
        session.push_reference(&[[0.1, 0.1]; 480], Some((&r, 0)));
        assert_eq!(session.staged_reference_len(), 480);

        let mut flagged = meta(Instant::now(), Duration::ZERO, 480);
        flagged.discontinuity = true;
        let capture: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
        let mut out = Vec::new();
        session.push_capture(&capture, Some((&flagged, 0)), &mut out);
        assert_eq!(out, capture, "flagged capture bypasses byte-identically");
        assert_eq!(
            session.staged_reference_len(),
            480,
            "a capture fault must keep the staged reference"
        );

        let c = meta(Instant::now(), Duration::ZERO, 480);
        session.push_capture(&[0.1; 480], Some((&c, 0)), &mut out);
        assert_eq!(session.processed_frames(), 1);
        assert_eq!(
            session.staged_reference_len(),
            0,
            "the kept reference feeds the next processed frame"
        );
    }

    #[test]
    fn a_render_frame_split_across_batches_uses_the_older_offset_adjusted_meta() {
        let mut session = Session::playback(RATE, RATE, 2);
        let t_a = Instant::now() - Duration::from_millis(20);
        let a = meta(t_a, Duration::from_millis(50), 340);
        // Offset 240 into batch A: the first staged sample is 5 ms younger than t_a.
        session.push_reference(&[[0.1, 0.1]; 100], Some((&a, 240)));
        let b = meta(Instant::now(), Duration::from_millis(99), 380);
        session.push_reference(&[[0.2, 0.2]; 380], Some((&b, 0)));

        let mut out = Vec::new();
        let c = meta(t_a, Duration::from_millis(10), 480);
        session.push_capture(&[0.1; 480], Some((&c, 0)), &mut out);
        // d_r − (now − (t_a + 5 ms)) + d_c + (now − t_a) = 50 + 10 + 5 ms.
        assert_eq!(session.last_delay(), Some(Duration::from_millis(65)));
    }

    #[test]
    fn a_negative_render_term_floors_the_sum_at_zero() {
        let mut session = Session::playback(RATE, RATE, 2);
        let t_r = Instant::now() - Duration::from_millis(100);
        let r = meta(t_r, Duration::from_millis(1), 480);
        session.push_reference(&[[0.1, 0.1]; 480], Some((&r, 0)));

        let mut out = Vec::new();
        let t_c = Instant::now() + Duration::from_millis(50);
        let c = meta(t_c, Duration::from_millis(2), 480);
        session.push_capture(&[0.1; 480], Some((&c, 0)), &mut out);
        // Render term ≈ 1 − 100 ms; capture term 2 ms; the sum floors at zero.
        assert_eq!(session.last_delay(), Some(Duration::ZERO));
    }

    #[test]
    fn a_reference_backlog_resets_and_bypasses_byte_identically() {
        let mut session = Session::playback(RATE, RATE, 2);
        let r = meta(Instant::now(), Duration::ZERO, 2000);
        let faulted = session.push_reference(&[[0.1, 0.1]; 2000], Some((&r, 0)));
        assert!(faulted, "a backlog fault must be reported to the caller");
        assert_eq!(
            session.staged_reference_len(),
            0,
            "a backlog beyond four render frames clears the staging"
        );

        let capture: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
        let mut out = Vec::new();
        let c = meta(Instant::now(), Duration::ZERO, 480);
        session.push_capture(&capture, Some((&c, 0)), &mut out);
        assert_eq!(out, capture, "the fault bypasses capture byte-identically");
        assert_eq!(session.processed_frames(), 0);

        let r2 = meta(Instant::now(), Duration::ZERO, 480);
        let clean = session.push_reference(&[[0.1, 0.1]; 480], Some((&r2, 0)));
        assert!(!clean, "a clean push must not report a fault");
        let c2 = meta(Instant::now(), Duration::ZERO, 480);
        session.push_capture(&capture, Some((&c2, 0)), &mut out);
        assert_eq!(
            session.processed_frames(),
            1,
            "processing resumes after clean reference arrives"
        );
    }

    #[test]
    fn a_reference_discontinuity_resets_and_bypasses_byte_identically() {
        let mut session = Session::playback(RATE, RATE, 2);
        let mut flagged = meta(Instant::now(), Duration::ZERO, 480);
        flagged.discontinuity = true;
        let faulted = session.push_reference(&[[0.1, 0.1]; 480], Some((&flagged, 0)));
        assert!(
            faulted,
            "a discontinuity fault must be reported to the caller"
        );
        assert_eq!(session.staged_reference_len(), 0);

        let capture: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
        let mut out = Vec::new();
        let c = meta(Instant::now(), Duration::ZERO, 480);
        session.push_capture(&capture, Some((&c, 0)), &mut out);
        assert_eq!(out, capture);
        assert_eq!(session.processed_frames(), 0);
    }

    #[test]
    fn orphan_reference_frames_reset_and_bypass() {
        let mut session = Session::playback(RATE, RATE, 2);
        let faulted = session.push_reference(&[[0.1, 0.1]; 100], None);
        assert!(faulted, "an orphan fault must be reported to the caller");

        let capture: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
        let mut out = Vec::new();
        let c = meta(Instant::now(), Duration::ZERO, 480);
        session.push_capture(&capture, Some((&c, 0)), &mut out);
        assert_eq!(out, capture);
        assert_eq!(session.processed_frames(), 0);
    }

    #[test]
    fn unequal_rates_frame_at_each_sides_own_rate() {
        let mut session = Session::playback(48_000, 44_100, 2);
        let mut out = Vec::new();
        for _ in 0..10 {
            let r = meta(Instant::now(), Duration::ZERO, 441);
            session.push_reference(&[[0.1, 0.1]; 100], Some((&r, 0)));
            session.push_reference(&[[0.1, 0.1]; 341], Some((&r, 100)));
            let c = meta(Instant::now(), Duration::ZERO, 480);
            session.push_capture(&[0.1; 33], Some((&c, 0)), &mut out);
            session.push_capture(&[0.1; 447], Some((&c, 33)), &mut out);
        }
        assert_eq!(
            out.len(),
            4800,
            "each paired frame consumes 480 capture samples"
        );
        assert_eq!(
            session.staged_reference_len(),
            0,
            "each paired frame consumes 441 reference frames"
        );
        assert_eq!(session.processed_frames(), 10);
    }

    fn run_cancellation(session: &mut Session, frames: usize) -> (f64, f64) {
        let left = noise(frames * FRAME);
        let capture = delayed_echo(&left);
        let mut out_energy = 0.0;
        let mut capture_energy = 0.0;
        for i in 0..frames {
            let reference: Vec<[f32; 2]> = left[i * FRAME..(i + 1) * FRAME]
                .iter()
                .map(|&l| [l, -l])
                .collect();
            let now = Instant::now();
            let r = meta(now, Duration::from_millis(10), FRAME);
            session.push_reference(&reference, Some((&r, 0)));
            let frame = &capture[i * FRAME..(i + 1) * FRAME];
            let c = meta(now, Duration::ZERO, FRAME);
            let mut out = Vec::new();
            session.push_capture(frame, Some((&c, 0)), &mut out);
            assert_eq!(out.len(), FRAME);
            if i >= frames - TAIL {
                out_energy += energy(&out);
                capture_energy += energy(frame);
            }
        }
        (out_energy, capture_energy)
    }

    #[test]
    fn anti_phase_stereo_cancellation_survives_the_session_path() {
        let mut session = Session::playback(RATE, RATE, 2);
        let (out, cap) = run_cancellation(&mut session, FRAMES_FED);
        assert!(
            out < 0.10 * cap,
            "session framing must not break cancellation: out {out}, capture {cap}"
        );
    }

    #[test]
    fn cancellation_reconverges_after_a_reset() {
        let mut session = Session::playback(RATE, RATE, 2);
        run_cancellation(&mut session, FRAMES_FED);

        session.push_reference(&[[0.5, 0.5]; 10], None);
        let capture: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
        let mut out = Vec::new();
        let c = meta(Instant::now(), Duration::ZERO, 480);
        session.push_capture(&capture, Some((&c, 0)), &mut out);
        assert_eq!(
            out, capture,
            "the fault bypasses while the processor restarts"
        );

        let (out, cap) = run_cancellation(&mut session, FRAMES_FED);
        assert!(
            out < 0.10 * cap,
            "a rebuilt processor must reconverge: out {out}, capture {cap}"
        );
    }

    #[test]
    fn cancels_a_delayed_mono_echo() {
        let mut processor = Processor::new(RATE, RATE, 1);
        let reference = noise(FRAMES_FED * FRAME);
        let capture = delayed_echo(&reference);
        let (out, cap) = tail_energies(
            &mut processor,
            |i| vec![reference[i * FRAME..(i + 1) * FRAME].to_vec()],
            &capture,
        );
        assert!(
            out < 0.10 * cap,
            "echo must cancel: out energy {out}, capture energy {cap}"
        );
    }

    #[test]
    fn distinct_stereo_channels_survive_to_the_canceller() {
        let mut processor = Processor::new(RATE, RATE, 2);
        let left = noise(FRAMES_FED * FRAME);
        let right: Vec<f32> = left.iter().map(|&s| -s).collect();
        let capture = delayed_echo(&left);
        let (out, cap) = tail_energies(
            &mut processor,
            |i| {
                vec![
                    left[i * FRAME..(i + 1) * FRAME].to_vec(),
                    right[i * FRAME..(i + 1) * FRAME].to_vec(),
                ]
            },
            &capture,
        );
        assert!(
            out < 0.10 * cap,
            "an anti-phase downmix cancels nothing: out energy {out}, capture energy {cap}"
        );
    }

    #[test]
    fn a_60_hz_tone_survives_without_high_pass_filtering() {
        let mut processor = Processor::new(RATE, RATE, 1);
        let capture = tone(60.0, FRAMES_FED * FRAME);
        let (out, cap) = tail_energies(&mut processor, |_| vec![vec![0.0; FRAME]], &capture);
        // AEC3 itself shaves ~12% at 60 Hz (bin 0); the enforced high-pass leaves under 1%.
        assert!(
            out >= 0.80 * cap,
            "a high-pass filter would remove 60 Hz: out energy {out}, capture energy {cap}"
        );
    }

    #[test]
    fn an_18_khz_tone_survives_full_band_processing() {
        let mut processor = Processor::new(RATE, RATE, 1);
        let capture = tone(18_000.0, FRAMES_FED * FRAME);
        let (out, cap) = tail_energies(&mut processor, |_| vec![vec![0.0; FRAME]], &capture);
        assert!(
            out >= 0.90 * cap,
            "a 32 kHz pipeline would band-limit 18 kHz away: out energy {out}, capture energy {cap}"
        );
    }
}
