use std::io::Cursor;

use super::clip::{ClipError, PreparedClip};

const IRS: [(&[u8], &str); 5] = [
    (include_bytes!("../../assets/brir/M-030.wav"), "R30°"),
    (include_bytes!("../../assets/brir/M+030.wav"), "L30°"),
    (include_bytes!("../../assets/brir/M-060.wav"), "R60°"),
    (include_bytes!("../../assets/brir/M+060.wav"), "L60°"),
    (include_bytes!("../../assets/brir/M+000.wav"), "0°"),
];

const CENTRE: usize = 4;

pub(crate) struct Seat {
    label: &'static str,
    ir: Vec<f32>,
}

impl Seat {
    fn prepare((bytes, label): (&[u8], &'static str), target_rate: u32) -> Result<Seat, ClipError> {
        let clip = PreparedClip::from_reader(Cursor::new(bytes), target_rate)?;
        Ok(Seat {
            label,
            ir: normalise(clip.into_samples()),
        })
    }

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
}

// Scales sum of squares over both channels to 1.0; f64 throughout as in mix::mix so f32 rounding can't drift the energy.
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
