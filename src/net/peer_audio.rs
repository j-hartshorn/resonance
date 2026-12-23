use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ringbuf::traits::{Observer, Producer};

use crate::audio::brir::Brirs;
use crate::audio::codec;
use crate::audio::convolve::Convolver;
use crate::audio::playback::{PlayoutControl, PlayoutProducer, crossfade_frames};
use crate::audio::resample::StreamResampler;
use crate::net::jitter::Output;
use crate::seat::Direction;
use crate::tuning::{CONVOLVE_PARTITION_LEN, DRY_LANE_SCALE};

const FRAME_SAMPLES: usize = crate::tuning::samples_at_rate(crate::tuning::AUDIO_FRAME_MS, 48_000);

/// One pitch period of any voice above 80 Hz fits between these, in 48 kHz samples.
const SHORTEST_CUT: usize = 240;
const LONGEST_CUT: usize = 600;
const JOIN: usize = 240;

pub(crate) struct InboundInput {
    pub(crate) output_rate: u32,
    pub(crate) brirs: Brirs,
    pub(crate) playout: PlayoutProducer,
    pub(crate) reset: PlayoutControl,
    pub(crate) overflows: Arc<AtomicU64>,
}

pub(crate) struct InboundRenderer {
    output_rate: u32,
    brirs: Brirs,
    playout: PlayoutProducer,
    reset: PlayoutControl,
    overflows: Arc<AtomicU64>,
    decoder: codec::Decoder,
    resampler: StreamResampler,
    scratch: Vec<f32>,
    accum: Vec<f32>,
    centre: Convolver,
    centre_l: Vec<f32>,
    centre_r: Vec<f32>,
    spatial: Option<Convolver>,
    spatial_l: Vec<f32>,
    spatial_r: Vec<f32>,
    fade: Option<usize>,
    fade_frames: usize,
    quintets: Vec<[f32; 5]>,
}

impl InboundRenderer {
    pub(crate) fn new(input: InboundInput) -> Self {
        let centre = Convolver::new(input.brirs.centre().ir());
        Self {
            output_rate: input.output_rate,
            brirs: input.brirs,
            playout: input.playout,
            reset: input.reset,
            overflows: input.overflows,
            decoder: codec::Decoder::new().expect("Opus decoder initialises"),
            resampler: new_inbound_resampler(input.output_rate),
            scratch: Vec::new(),
            accum: Vec::new(),
            centre,
            centre_l: Vec::new(),
            centre_r: Vec::new(),
            spatial: None,
            spatial_l: Vec::new(),
            spatial_r: Vec::new(),
            fade: None,
            fade_frames: crossfade_frames(input.output_rate),
            quintets: Vec::new(),
        }
    }

    pub(crate) fn output(&self) -> Output {
        let wire_samples = |frames: u64| frames * 48_000 / u64::from(self.output_rate);
        Output {
            queued: wire_samples(self.playout.occupied_len() as u64),
            callback: wire_samples(self.reset.callback_frames()),
        }
    }

    pub(crate) fn play(
        &mut self,
        packet: &[u8],
        direction: Option<Direction>,
    ) -> Result<(), codec::CodecError> {
        let samples = self.decoder.decode(packet)?.to_vec();
        self.render(&samples, direction);
        Ok(())
    }

    /// Plays two packets with up to `excess` samples removed, returning how many were.
    pub(crate) fn play_shortened(
        &mut self,
        packets: [&[u8]; 2],
        excess: usize,
        direction: Option<Direction>,
    ) -> Result<usize, codec::CodecError> {
        let mut samples = Vec::new();
        for packet in packets {
            samples.extend_from_slice(self.decoder.decode(packet)?);
        }
        let full = samples.len();
        shorten(&mut samples, excess);
        self.render(&samples, direction);
        Ok(full - samples.len())
    }

    pub(crate) fn conceal(
        &mut self,
        direction: Option<Direction>,
    ) -> Result<(), codec::CodecError> {
        let samples = self.decoder.conceal()?.to_vec();
        self.render(&samples, direction);
        Ok(())
    }

    pub(crate) fn fade_out(
        &mut self,
        direction: Option<Direction>,
    ) -> Result<(), codec::CodecError> {
        let mut samples = self.decoder.conceal()?.to_vec();
        let len = samples.len() as f32;
        for (index, sample) in samples.iter_mut().enumerate() {
            *sample *= 1.0 - (index + 1) as f32 / len;
        }
        self.render(&samples, direction);
        Ok(())
    }

    pub(crate) fn silence(&mut self, direction: Option<Direction>) {
        self.render(&[0.0; FRAME_SAMPLES], direction);
    }

    fn render(&mut self, samples: &[f32], direction: Option<Direction>) {
        self.set_direction(direction);

        self.scratch.clear();
        self.resampler.push(samples, &mut self.scratch);
        self.accum.extend_from_slice(&self.scratch);
        let block_len = self.accum.len() / CONVOLVE_PARTITION_LEN * CONVOLVE_PARTITION_LEN;
        if block_len == 0 {
            return;
        }

        self.centre_l.resize(block_len, 0.0);
        self.centre_r.resize(block_len, 0.0);
        self.centre.process(
            &self.accum[..block_len],
            &mut self.centre_l,
            &mut self.centre_r,
        );

        let spatial_engaged = self.spatial.is_some();
        if let Some(spatial) = &mut self.spatial {
            self.spatial_l.resize(block_len, 0.0);
            self.spatial_r.resize(block_len, 0.0);
            spatial.process(
                &self.accum[..block_len],
                &mut self.spatial_l,
                &mut self.spatial_r,
            );
        }

        self.quintets.clear();
        let fade_frames = self.fade_frames;
        for index in 0..block_len {
            let dry = self.accum[index] * DRY_LANE_SCALE;
            let (spatial_l, spatial_r) = if spatial_engaged {
                match self.fade {
                    Some(position) => {
                        let weight = (position + 1) as f32 / fade_frames as f32;
                        (
                            dry * (1.0 - weight) + self.spatial_l[index] * weight,
                            dry * (1.0 - weight) + self.spatial_r[index] * weight,
                        )
                    }
                    None => (self.spatial_l[index], self.spatial_r[index]),
                }
            } else {
                (dry, dry)
            };
            if let Some(position) = &mut self.fade {
                *position += 1;
                if *position >= fade_frames {
                    self.fade = None;
                }
            }
            self.quintets.push([
                dry,
                self.centre_l[index],
                self.centre_r[index],
                spatial_l,
                spatial_r,
            ]);
        }

        let pushed = self.playout.push_slice(&self.quintets);
        let dropped = self.quintets.len() - pushed;
        if dropped > 0 {
            self.overflows.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        self.accum.drain(..block_len);
    }

    pub(crate) fn reset_for_attempt(&mut self, direction: Option<Direction>) {
        self.decoder = codec::Decoder::new().expect("Opus decoder initialises");
        self.reset_render_state();
        self.set_direction(direction);
    }

    pub(crate) fn set_direction(&mut self, direction: Option<Direction>) {
        match direction {
            Some(direction) if self.spatial.is_none() => {
                self.spatial = Some(Convolver::new(self.brirs.seat_for(direction).ir()));
                self.fade = Some(0);
            }
            None => {
                self.spatial = None;
                self.fade = None;
            }
            Some(_) => {}
        }
    }

    fn reset_render_state(&mut self) {
        self.reset.bump();
        self.resampler = new_inbound_resampler(self.output_rate);
        self.accum.clear();
        self.centre.reset();
        self.spatial = None;
        self.fade = None;
    }
}

/// Removes the stretch, up to `excess` samples, whose ends sound most alike, and blends the join.
fn shorten(samples: &mut Vec<f32>, excess: usize) {
    let longest = excess.min(LONGEST_CUT);
    if longest < SHORTEST_CUT || samples.len() < longest + JOIN {
        return;
    }
    let likeness = |cut: usize| {
        let (before, after) = (&samples[..JOIN], &samples[cut..cut + JOIN]);
        let product: f32 = before.iter().zip(after).map(|(a, b)| a * b).sum();
        let energy: f32 = after.iter().map(|sample| sample * sample).sum();
        product / (energy + 1e-9).sqrt()
    };
    let cut = (SHORTEST_CUT..=longest)
        .max_by(|&a, &b| likeness(a).total_cmp(&likeness(b)))
        .expect("the range is not empty");
    for index in 0..JOIN {
        let weight = (index + 1) as f32 / JOIN as f32;
        samples[cut + index] = samples[index] * (1.0 - weight) + samples[cut + index] * weight;
    }
    samples.drain(..cut);
}

fn new_inbound_resampler(output_rate: u32) -> StreamResampler {
    StreamResampler::new(48_000, output_rate).expect("wire rate supports output resampling")
}

pub(crate) struct OutboundSender {
    capture_rate: u32,
    resampler: StreamResampler,
    accumulated: Vec<f32>,
    encoder: codec::Encoder,
}

impl OutboundSender {
    pub(crate) fn new(capture_rate: u32) -> Self {
        Self {
            capture_rate,
            resampler: new_resampler(capture_rate),
            accumulated: Vec::new(),
            encoder: codec::Encoder::new().expect("Opus encoder initialises"),
        }
    }

    pub(crate) fn push(&mut self, samples: &[f32]) {
        self.resampler.push(samples, &mut self.accumulated);
    }

    pub(crate) fn next_packet(&mut self) -> Option<Vec<u8>> {
        if self.accumulated.len() < FRAME_SAMPLES {
            return None;
        }
        let packet = self
            .encoder
            .encode(&self.accumulated[..FRAME_SAMPLES])
            .expect("a canonical frame encodes")
            .to_vec();
        self.accumulated.drain(..FRAME_SAMPLES);
        Some(packet)
    }

    pub(crate) fn finish(&mut self) {
        self.resampler.flush(&mut self.accumulated);
        let remainder = self.accumulated.len() % FRAME_SAMPLES;
        if remainder != 0 {
            self.accumulated
                .resize(self.accumulated.len() + FRAME_SAMPLES - remainder, 0.0);
        }
    }

    pub(crate) fn reset_for_mute(&mut self) {
        self.accumulated.clear();
        self.resampler = new_resampler(self.capture_rate);
    }

    #[allow(dead_code)]
    pub(crate) fn reset_for_attempt(&mut self) {
        self.reset_for_mute();
        self.encoder = codec::Encoder::new().expect("Opus encoder initialises");
    }
}

fn new_resampler(capture_rate: u32) -> StreamResampler {
    StreamResampler::new(capture_rate, 48_000).expect("capture rate supports send resampling")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::brir::Brirs;
    use crate::audio::codec::Decoder;
    use crate::audio::convolve::Convolver;
    use crate::audio::playback::{crossfade_frames, live_core};
    use crate::audio::resample::StreamResampler;
    use crate::seat::Direction;
    use crate::tuning::{CONVOLVE_PARTITION_LEN, DRY_LANE_SCALE};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Consumer, Split};
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    fn samples(start: usize, len: usize) -> Vec<f32> {
        (start..start + len)
            .map(|index| {
                let time = index as f32 / 48_000.0;
                0.3 * (std::f32::consts::TAU * 220.0 * time).sin()
                    + 0.2 * (std::f32::consts::TAU * 880.0 * time).sin()
            })
            .collect()
    }

    fn drain(sender: &mut OutboundSender) -> Vec<Vec<u8>> {
        let mut packets = Vec::new();
        while let Some(packet) = sender.next_packet() {
            packets.push(packet);
        }
        packets
    }

    fn encode(frames: &[Vec<f32>]) -> Vec<Vec<u8>> {
        let mut encoder = codec::Encoder::new().unwrap();
        frames
            .iter()
            .map(|frame| encoder.encode(frame).unwrap().to_vec())
            .collect()
    }

    #[test]
    fn arbitrary_pcm_chunks_emit_owned_10_ms_packets() {
        let input = samples(0, 960);
        let mut sender = OutboundSender::new(48_000);
        let mut packets = Vec::new();

        for chunk in [&input[..1], &input[1..240], &input[240..719], &input[719..]] {
            sender.push(chunk);
            packets.extend(drain(&mut sender));
        }

        assert_eq!(
            packets,
            encode(&[input[..480].to_vec(), input[480..].to_vec()])
        );
        sender.finish();
        assert!(sender.next_packet().is_none());
    }

    #[test]
    fn finish_zero_pads_exactly_one_nonempty_tail() {
        let input = samples(0, 480 * 2 + 137);
        let mut sender = OutboundSender::new(48_000);
        sender.push(&input);
        sender.finish();

        let mut tail = input[960..].to_vec();
        tail.resize(480, 0.0);
        assert_eq!(
            drain(&mut sender),
            encode(&[input[..480].to_vec(), input[480..960].to_vec(), tail,])
        );
        assert!(sender.next_packet().is_none());
    }

    #[test]
    fn finish_drains_a_non_48_khz_resampler_before_padding() {
        let input = samples(0, 735);
        let mut sender = OutboundSender::new(44_100);
        sender.push(&input);
        sender.finish();

        let mut resampler = StreamResampler::new(44_100, 48_000).unwrap();
        let mut resampled = Vec::new();
        resampler.push(&input, &mut resampled);
        resampler.flush(&mut resampled);
        let mut expected_frames = resampled
            .chunks(480)
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        expected_frames.last_mut().unwrap().resize(480, 0.0);

        assert_eq!(drain(&mut sender), encode(&expected_frames));
    }

    #[test]
    fn mute_reset_drops_accumulated_audio_and_resampler_state_but_preserves_encoder() {
        let first = samples(0, 4_410);
        let stale = samples(4_410, 137);
        let fresh = samples(4_547, 4_410);
        let mut sender = OutboundSender::new(44_100);
        sender.push(&first);
        let first_packet = sender.next_packet().unwrap();
        sender.push(&stale);
        sender.reset_for_mute();
        sender.push(&fresh);

        let mut first_resampler = StreamResampler::new(44_100, 48_000).unwrap();
        let mut first_resampled = Vec::new();
        first_resampler.push(&first, &mut first_resampled);
        let mut fresh_resampler = StreamResampler::new(44_100, 48_000).unwrap();
        let mut fresh_resampled = Vec::new();
        fresh_resampler.push(&fresh, &mut fresh_resampled);

        assert_eq!(
            vec![first_packet, sender.next_packet().unwrap()],
            encode(&[
                first_resampled[..480].to_vec(),
                fresh_resampled[..480].to_vec(),
            ])
        );
    }

    #[test]
    fn attempt_reset_recreates_the_encoder() {
        let first = samples(0, 480);
        let fresh = samples(480, 480);
        let mut sender = OutboundSender::new(48_000);
        sender.push(&first);
        let _ = sender.next_packet().unwrap();
        sender.reset_for_attempt();
        sender.push(&fresh);

        assert_eq!(
            sender.next_packet().unwrap(),
            codec::Encoder::new().unwrap().encode(&fresh).unwrap()
        );
    }

    #[test]
    fn accepted_packet_reaches_the_expected_ahead_spatial_lanes() {
        let input = samples(0, FRAME_SAMPLES);
        let mut sender = OutboundSender::new(48_000);
        sender.push(&input);
        let packet = sender.next_packet().unwrap();
        let decoded = Decoder::new().unwrap().decode(&packet).unwrap().to_vec();
        let (playout, mut consumer) = HeapRb::<[f32; 5]>::new(2048).split();
        let reset = live_core(48_000, 1, 1, 1, 1).reset;
        let mut renderer = InboundRenderer::new(InboundInput {
            output_rate: 48_000,
            brirs: Brirs::prepare(48_000).unwrap(),
            playout,
            reset,
            overflows: Arc::new(AtomicU64::new(0)),
        });

        renderer.play(&packet, Some(Direction::Ahead)).unwrap();

        let block_len = decoded.len() / CONVOLVE_PARTITION_LEN * CONVOLVE_PARTITION_LEN;
        let emitted = &decoded[..block_len];
        let brirs = Brirs::prepare(48_000).unwrap();
        let mut centre = Convolver::new(brirs.centre().ir());
        let mut left = vec![0.0; block_len];
        let mut right = vec![0.0; block_len];
        centre.process(emitted, &mut left, &mut right);
        let fade_frames = crossfade_frames(48_000);

        for index in 0..block_len {
            let quintet = consumer.try_pop().unwrap();
            let dry = emitted[index] * DRY_LANE_SCALE;
            let weight = (index + 1) as f32 / fade_frames as f32;
            assert_eq!(quintet[0], dry);
            assert_eq!(quintet[1], left[index]);
            assert_eq!(quintet[2], right[index]);
            assert_eq!(quintet[3], dry * (1.0 - weight) + left[index] * weight);
            assert_eq!(quintet[4], dry * (1.0 - weight) + right[index] * weight);
        }
        assert!(consumer.try_pop().is_none());
    }

    #[test]
    fn shortening_removes_whole_pitch_periods_without_a_click() {
        let period = 320;
        let tone =
            |index: usize| 0.5 * (std::f32::consts::TAU * index as f32 / period as f32).sin();
        let mut samples: Vec<f32> = (0..960).map(tone).collect();

        shorten(&mut samples, 600);

        assert_eq!(samples.len(), 960 - period);
        for (index, sample) in samples.iter().enumerate() {
            assert!((sample - tone(index)).abs() < 1e-3, "sample {index} jumped");
        }
    }

    #[test]
    fn shortening_never_removes_more_than_the_excess() {
        for excess in [0, 239, 240, 300] {
            let mut samples = samples(0, 960);
            shorten(&mut samples, excess);
            assert!(960 - samples.len() <= excess);
        }
    }
}
