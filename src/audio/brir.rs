use std::io::Cursor;

use super::clip::{ClipError, PreparedClip};
use crate::seat::Direction;

const IRS: [(&[u8], &str); 5] = [
    (include_bytes!("../../assets/brir/M-030.wav"), "R30°"),
    (include_bytes!("../../assets/brir/M+030.wav"), "L30°"),
    (include_bytes!("../../assets/brir/M-060.wav"), "R60°"),
    (include_bytes!("../../assets/brir/M+060.wav"), "L60°"),
    (include_bytes!("../../assets/brir/M+000.wav"), "0°"),
];

const CENTRE: usize = 4;

pub(crate) struct Seat {
    #[cfg(test)]
    label: &'static str,
    ir: Vec<f32>,
}

impl Seat {
    fn prepare(
        (bytes, _label): (&[u8], &'static str),
        target_rate: u32,
    ) -> Result<Seat, ClipError> {
        let clip = PreparedClip::from_reader(Cursor::new(bytes), target_rate)?;
        Ok(Seat {
            #[cfg(test)]
            label: _label,
            ir: normalise(clip.into_samples()),
        })
    }

    #[cfg(test)]
    pub(crate) fn label(&self) -> &'static str {
        self.label
    }

    pub(crate) fn ir(&self) -> &[f32] {
        &self.ir
    }
}

pub(crate) struct Brirs {
    seats: [Seat; 5],
}

impl Brirs {
    pub(crate) fn prepare(target_rate: u32) -> Result<Brirs, ClipError> {
        Ok(Brirs {
            seats: [
                Seat::prepare(IRS[0], target_rate)?,
                Seat::prepare(IRS[1], target_rate)?,
                Seat::prepare(IRS[2], target_rate)?,
                Seat::prepare(IRS[3], target_rate)?,
                Seat::prepare(IRS[4], target_rate)?,
            ],
        })
    }

    pub(crate) fn assign(&self, voices: usize) -> &[Seat] {
        &self.seats[..voices]
    }

    pub(crate) fn centre(&self) -> &Seat {
        &self.seats[CENTRE]
    }

    pub(crate) fn seat_for(&self, direction: Direction) -> &Seat {
        let index = match direction {
            Direction::Right30 => 0,
            Direction::Left30 => 1,
            Direction::Right60 => 2,
            Direction::Left60 => 3,
            Direction::Ahead => CENTRE,
        };
        &self.seats[index]
    }
}

// Scales sum of squares over both channels to 1.0; accumulated and scaled in f64, narrowed once per sample.
fn normalise(mut samples: Vec<f32>) -> Vec<f32> {
    let energy: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    if energy > 0.0 {
        let scale = energy.sqrt().recip();
        for sample in &mut samples {
            *sample = (f64::from(*sample) * scale) as f32;
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::{Brirs, IRS};
    use crate::audio::clip::PreparedClip;
    use std::io::Cursor;

    const IR_FRAMES: usize = 16_384;

    fn prepared(bytes: &[u8], rate: u32) -> Vec<f32> {
        let mut samples = PreparedClip::from_reader(Cursor::new(bytes), rate)
            .unwrap()
            .into_samples();
        let energy: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let scale = energy.sqrt().recip();
        for sample in &mut samples {
            *sample = (f64::from(*sample) * scale) as f32;
        }
        samples
    }

    fn energy(samples: &[f32]) -> f64 {
        samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum()
    }

    fn ears(ir: &[f32]) -> (Vec<f32>, Vec<f32>) {
        let left = ir.iter().step_by(2).copied().collect();
        let right = ir.iter().skip(1).step_by(2).copied().collect();
        (left, right)
    }

    fn onset(channel: &[f32]) -> usize {
        let peak = channel.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        let threshold = 0.1 * peak;
        channel
            .iter()
            .position(|&s| s.abs() >= threshold)
            .expect("a non-silent channel has an onset")
    }

    #[test]
    fn embedded_irs_decode_as_stereo_at_48k() {
        for (bytes, _) in IRS {
            let clip = PreparedClip::from_reader(Cursor::new(bytes), 48_000).unwrap();
            assert_eq!(clip.channels(), 2);
            assert_eq!(clip.sample_rate(), 48_000);
            assert_eq!(clip.frames(), IR_FRAMES);
        }
    }

    #[test]
    fn each_seat_pair_has_unit_energy_at_48k() {
        let brirs = Brirs::prepare(48_000).unwrap();
        for seat in brirs.assign(5) {
            let energy = energy(seat.ir());
            assert!((energy - 1.0).abs() < 1e-4, "energy {energy}");
        }
    }

    #[test]
    fn resampling_preserves_unit_energy() {
        let brirs = Brirs::prepare(44_100).unwrap();
        for seat in brirs.assign(5) {
            assert_ne!(
                seat.ir().len() / 2,
                IR_FRAMES,
                "expected the resampled frame count to differ from 48 kHz"
            );
            let energy = energy(seat.ir());
            assert!((energy - 1.0).abs() < 1e-4, "energy {energy}");
        }
    }

    #[test]
    fn every_cli_permitted_voice_count_has_a_seat() {
        let brirs = Brirs::prepare(48_000).unwrap();
        assert_eq!(
            brirs.assign(crate::cli::MAX_INPUT_FILES).len(),
            crate::cli::MAX_INPUT_FILES,
            "raising MAX_INPUT_FILES past the seat count would panic at runtime"
        );
    }

    #[test]
    fn each_seat_leads_with_the_ear_its_label_names() {
        let brirs = Brirs::prepare(48_000).unwrap();
        for seat in brirs.assign(4) {
            let (left, right) = ears(seat.ir());
            let (near, far, ear) = if seat.label().starts_with('L') {
                (left, right, "left")
            } else {
                (right, left, "right")
            };
            assert!(
                onset(&near) < onset(&far),
                "{}: the {ear} ear must hear the direct sound first",
                seat.label()
            );
            assert!(
                energy(&near) > 2.0 * energy(&far),
                "{}: the {ear} ear must carry the dominant energy",
                seat.label()
            );
        }
    }

    #[test]
    fn the_centre_seat_is_symmetric_between_ears() {
        let brirs = Brirs::prepare(48_000).unwrap();
        let (left, right) = ears(brirs.centre().ir());
        let onset_gap = onset(&left).abs_diff(onset(&right));
        assert!(onset_gap <= 8, "onset gap {onset_gap} samples");
        let ratio = energy(&left) / energy(&right);
        assert!((0.8..=1.25).contains(&ratio), "energy ratio {ratio}");
    }

    #[test]
    fn mirrored_seats_swap_their_ear_asymmetry() {
        let brirs = Brirs::prepare(48_000).unwrap();
        let seats = brirs.assign(4);
        for (a, b) in [(&seats[0], &seats[1]), (&seats[2], &seats[3])] {
            let (a_left, a_right) = ears(a.ir());
            let (b_left, b_right) = ears(b.ir());
            let a_ratio = energy(&a_right) / energy(&a_left);
            let b_ratio = energy(&b_left) / energy(&b_right);
            let skew = a_ratio / b_ratio;
            assert!(
                (0.5..=2.0).contains(&skew),
                "{} vs {}: mirrored energy ratios diverge, skew {skew}",
                a.label(),
                b.label()
            );
        }
    }

    #[test]
    fn seat_assignment_follows_fill_order_with_matching_irs() {
        let brirs = Brirs::prepare(48_000).unwrap();
        // File -> label pinned independently of the production IRS ordering.
        let expected: [(&str, Vec<f32>); 5] = [
            (
                "R30°",
                prepared(include_bytes!("../../assets/brir/M-030.wav"), 48_000),
            ),
            (
                "L30°",
                prepared(include_bytes!("../../assets/brir/M+030.wav"), 48_000),
            ),
            (
                "R60°",
                prepared(include_bytes!("../../assets/brir/M-060.wav"), 48_000),
            ),
            (
                "L60°",
                prepared(include_bytes!("../../assets/brir/M+060.wav"), 48_000),
            ),
            (
                "0°",
                prepared(include_bytes!("../../assets/brir/M+000.wav"), 48_000),
            ),
        ];

        for i in 0..5 {
            for j in i + 1..5 {
                assert_ne!(expected[i].1, expected[j].1, "IRs {i} and {j} must differ");
            }
        }

        for voices in [1usize, 2, 5] {
            let seats = brirs.assign(voices);
            assert_eq!(seats.len(), voices);
            for (seat, (label, ir)) in seats.iter().zip(&expected) {
                assert_eq!(seat.label(), *label);
                assert_eq!(seat.ir(), ir.as_slice());
            }
        }

        assert_eq!(brirs.centre().label(), "0°");
        assert_eq!(brirs.centre().ir(), expected[4].1.as_slice());
    }
}
