use crate::audio::codec;
use crate::audio::resample::StreamResampler;

const FRAME_SAMPLES: usize = crate::tuning::samples_at_rate(crate::tuning::AUDIO_FRAME_MS, 48_000);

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
    use crate::audio::resample::StreamResampler;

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
}
