use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

use crate::tuning::PEAK_CEILING;

pub(crate) struct ModeBuffers {
    pub(crate) dry: Vec<f32>,
    pub(crate) spatial: Vec<f32>,
    pub(crate) centred: Vec<f32>,
}

pub(crate) fn render(voices: &[Vec<f32>], seat_irs: &[&[f32]], centre_ir: &[f32]) -> ModeBuffers {
    assert_eq!(voices.len(), seat_irs.len());
    assert!(seat_irs.iter().all(|ir| ir.len() == centre_ir.len()));
    let ir_frames = centre_ir.len() / 2;
    let longest = voices.iter().map(Vec::len).max().unwrap_or(0);
    let out_frames = longest + ir_frames - 1;
    let mut planner = FftPlanner::<f64>::new();

    let mut mono = vec![0.0f64; longest];
    for voice in voices {
        for (m, &s) in mono.iter_mut().zip(voice) {
            *m += f64::from(s);
        }
    }

    let mut dry = vec![0.0f64; out_frames * 2];
    for (k, &m) in mono.iter().enumerate() {
        dry[2 * k] = m;
        dry[2 * k + 1] = m;
    }

    let mut left = vec![0.0f64; out_frames];
    let mut right = vec![0.0f64; out_frames];
    for (voice, &ir) in voices.iter().zip(seat_irs) {
        let signal: Vec<f64> = voice.iter().map(|&s| f64::from(s)).collect();
        let (ir_l, ir_r) = deinterleave(ir);
        accumulate(&mut left, &convolve(&mut planner, &signal, &ir_l));
        accumulate(&mut right, &convolve(&mut planner, &signal, &ir_r));
    }
    let mut spatial = interleave(&left, &right);

    let (centre_l, centre_r) = deinterleave(centre_ir);
    let mut centred = interleave(
        &convolve(&mut planner, &mono, &centre_l),
        &convolve(&mut planner, &mono, &centre_r),
    );

    calibrate(&mut dry, &mut spatial, &mut centred);

    ModeBuffers {
        dry: narrow(&dry),
        spatial: narrow(&spatial),
        centred: narrow(&centred),
    }
}

fn calibrate(dry: &mut [f64], spatial: &mut [f64], centred: &mut [f64]) {
    let dry_rms = rms(dry);
    if dry_rms > 0.0 {
        rms_match(spatial, dry_rms);
        rms_match(centred, dry_rms);
    }
    apply_shared_ceiling(&mut [dry, spatial, centred]);
}

fn rms(buf: &[f64]) -> f64 {
    if buf.is_empty() {
        return 0.0;
    }
    let sum: f64 = buf.iter().map(|&s| s * s).sum();
    (sum / buf.len() as f64).sqrt()
}

fn rms_match(buf: &mut [f64], target: f64) {
    let current = rms(buf);
    if current > 0.0 {
        let factor = target / current;
        for s in buf {
            *s *= factor;
        }
    }
}

fn narrow(buf: &[f64]) -> Vec<f32> {
    buf.iter().map(|&s| s as f32).collect()
}

fn convolve(planner: &mut FftPlanner<f64>, signal: &[f64], kernel: &[f64]) -> Vec<f64> {
    if signal.is_empty() || kernel.is_empty() {
        return Vec::new();
    }
    let out_len = signal.len() + kernel.len() - 1;
    let n = out_len.next_power_of_two();
    let forward = planner.plan_fft_forward(n);
    let inverse = planner.plan_fft_inverse(n);
    let mut a = padded(signal, n);
    let mut b = padded(kernel, n);
    forward.process(&mut a);
    forward.process(&mut b);
    for (x, y) in a.iter_mut().zip(&b) {
        *x *= *y;
    }
    inverse.process(&mut a);
    let scale = 1.0 / n as f64;
    a[..out_len].iter().map(|c| c.re * scale).collect()
}

fn padded(signal: &[f64], n: usize) -> Vec<Complex<f64>> {
    let mut buf = vec![Complex::new(0.0, 0.0); n];
    for (slot, &s) in buf.iter_mut().zip(signal) {
        slot.re = s;
    }
    buf
}

fn apply_shared_ceiling(buffers: &mut [&mut [f64]]) {
    let peak = buffers
        .iter()
        .flat_map(|b| b.iter())
        .fold(0.0f64, |m, &s| m.max(s.abs()));
    let ceiling = f64::from(PEAK_CEILING);
    if peak > ceiling {
        let scale = ceiling / peak;
        for buf in buffers.iter_mut() {
            for s in buf.iter_mut() {
                *s *= scale;
            }
        }
    }
}

fn deinterleave(ir: &[f32]) -> (Vec<f64>, Vec<f64>) {
    let frames = ir.len() / 2;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for frame in ir.as_chunks::<2>().0 {
        left.push(f64::from(frame[0]));
        right.push(f64::from(frame[1]));
    }
    (left, right)
}

fn interleave(left: &[f64], right: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0f64; left.len() * 2];
    for (k, (&l, &r)) in left.iter().zip(right).enumerate() {
        out[2 * k] = l;
        out[2 * k + 1] = r;
    }
    out
}

fn accumulate(target: &mut [f64], source: &[f64]) {
    for (t, &s) in target.iter_mut().zip(source) {
        *t += s;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuning::PEAK_CEILING;
    use rustfft::FftPlanner;

    fn rms_of(buf: &[f32]) -> f64 {
        if buf.is_empty() {
            return 0.0;
        }
        let sum: f64 = buf.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum / buf.len() as f64).sqrt()
    }

    fn peak_of(buf: &[f32]) -> f32 {
        buf.iter().fold(0.0f32, |m, &s| m.max(s.abs()))
    }

    fn impulse_ir(frames: usize, delay: usize, left: f32, right: f32) -> Vec<f32> {
        let mut ir = vec![0.0f32; frames * 2];
        ir[2 * delay] = left;
        ir[2 * delay + 1] = right;
        ir
    }

    // Independent time-domain oracle: no production convolve/deinterleave/interleave.
    fn naive_render(voices: &[Vec<f32>], irs: &[&[f32]], out_frames: usize) -> Vec<f64> {
        let mut out = vec![0.0f64; out_frames * 2];
        for (voice, ir) in voices.iter().zip(irs) {
            for (i, &s) in voice.iter().enumerate() {
                for (j, frame) in ir.as_chunks::<2>().0.iter().enumerate() {
                    out[2 * (i + j)] += f64::from(s) * f64::from(frame[0]);
                    out[2 * (i + j) + 1] += f64::from(s) * f64::from(frame[1]);
                }
            }
        }
        out
    }

    fn scale_factor(actual: &[f32], expected: &[f64]) -> f64 {
        let idx = argmax(expected);
        assert!(expected[idx].abs() > 0.0);
        let k = f64::from(actual[idx]) / expected[idx];
        assert!(
            k.is_finite() && k > 0.0,
            "calibration factor {k} must be a positive gain"
        );
        k
    }

    fn argmax(buf: &[f64]) -> usize {
        buf.iter().enumerate().fold(
            0,
            |best, (i, &v)| if v.abs() > buf[best].abs() { i } else { best },
        )
    }

    #[test]
    fn convolving_with_unit_impulse_reproduces_input() {
        let mut planner = FftPlanner::<f64>::new();
        let signal = vec![0.2, -0.5, 0.7, 0.1, -0.3];
        let out = convolve(&mut planner, &signal, &[1.0]);
        assert_eq!(out.len(), signal.len());
        for (o, s) in out.iter().zip(&signal) {
            assert!((o - s).abs() < 1e-9, "{o} vs {s}");
        }
    }

    #[test]
    fn delayed_impulse_shifts_content_by_the_delay() {
        let mut planner = FftPlanner::<f64>::new();
        let signal = vec![0.2, -0.5, 0.7];
        let kernel = vec![0.0, 0.0, 1.0];
        let out = convolve(&mut planner, &signal, &kernel);
        assert_eq!(out.len(), signal.len() + kernel.len() - 1);
        assert!(out[0].abs() < 1e-9);
        assert!(out[1].abs() < 1e-9);
        for (i, s) in signal.iter().enumerate() {
            assert!((out[i + 2] - s).abs() < 1e-9, "{} vs {s}", out[i + 2]);
        }
    }

    #[test]
    fn all_three_buffers_share_the_exact_expected_length() {
        let voices = vec![vec![0.1f32, 0.2, 0.3, 0.4, 0.5], vec![0.6, 0.7, 0.8]];
        let ir_frames = 4;
        let seat0 = impulse_ir(ir_frames, 1, 0.5, 0.3);
        let seat1 = impulse_ir(ir_frames, 0, 0.4, 0.6);
        let centre = impulse_ir(ir_frames, 2, 0.5, 0.5);
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1];
        let out = render(&voices, &seat_irs, &centre);
        let expected = (5 + ir_frames - 1) * 2;
        assert_eq!(out.dry.len(), expected);
        assert_eq!(out.spatial.len(), expected);
        assert_eq!(out.centred.len(), expected);
    }

    #[test]
    fn spatial_routes_each_voice_through_its_assigned_seat() {
        let voices = vec![
            vec![1.0f32, 0.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0],
            vec![0.0, 0.0, 1.0],
        ];
        let ir_frames = 3;
        let seat0 = impulse_ir(ir_frames, 1, 0.5, 0.2);
        let seat1 = impulse_ir(ir_frames, 0, 0.3, 0.7);
        let seat2 = impulse_ir(ir_frames, 2, 0.9, 0.1);
        let centre = impulse_ir(ir_frames, 0, 0.5, 0.5);
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1, &seat2];
        let out = render(&voices, &seat_irs, &centre);

        let out_frames = 4 + ir_frames - 1;
        let expected = naive_render(&voices, &seat_irs, out_frames);
        let k = scale_factor(&out.spatial, &expected);
        for (i, &e) in expected.iter().enumerate() {
            assert!(
                (f64::from(out.spatial[i]) - e * k).abs() < 1e-5,
                "sample {i}: {} vs {}",
                out.spatial[i],
                e * k
            );
        }
    }

    #[test]
    fn centred_equals_sum_of_per_voice_convolutions_with_the_zero_ir() {
        let voices = vec![vec![0.4f32, -0.2, 0.1], vec![0.3, 0.5, -0.1]];
        let ir_frames = 4;
        let seat0 = impulse_ir(ir_frames, 1, 0.5, 0.3);
        let seat1 = impulse_ir(ir_frames, 2, 0.4, 0.6);
        let centre = vec![0.6, 0.2, 0.1, 0.3, -0.2, 0.4, 0.05, -0.1];
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1];
        let out = render(&voices, &seat_irs, &centre);

        let out_frames = 3 + ir_frames - 1;
        let centre_irs: Vec<&[f32]> = vec![&centre, &centre];
        let expected = naive_render(&voices, &centre_irs, out_frames);
        let k = scale_factor(&out.centred, &expected);
        for (i, &e) in expected.iter().enumerate() {
            assert!(
                (f64::from(out.centred[i]) - e * k).abs() < 1e-5,
                "sample {i}: {} vs {}",
                out.centred[i],
                e * k
            );
        }
    }

    #[test]
    fn dry_is_the_exact_equal_weight_sum_in_both_ears_with_a_silent_tail() {
        let voices = vec![vec![0.2f32, -0.1, 0.05, 0.02, 0.01], vec![0.1, 0.05, -0.02]];
        let ir_frames = 4;
        let seat0 = impulse_ir(ir_frames, 1, 0.5, 0.3);
        let seat1 = impulse_ir(ir_frames, 2, 0.4, 0.6);
        let centre = impulse_ir(ir_frames, 0, 0.5, 0.5);
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1];
        let out = render(&voices, &seat_irs, &centre);

        let joint = peak_of(&out.dry)
            .max(peak_of(&out.spatial))
            .max(peak_of(&out.centred));
        assert!(joint < PEAK_CEILING, "fixture must stay below the ceiling");

        let longest = 5;
        let out_frames = longest + ir_frames - 1;
        assert_eq!(out.dry.len(), out_frames * 2);
        for i in 0..out_frames {
            let expected = if i < longest {
                (voices
                    .iter()
                    .map(|v| f64::from(v.get(i).copied().unwrap_or(0.0)))
                    .sum::<f64>()) as f32
            } else {
                0.0
            };
            assert_eq!(out.dry[2 * i], expected, "left sample {i}");
            assert_eq!(out.dry[2 * i + 1], out.dry[2 * i], "right sample {i}");
        }
    }

    #[test]
    fn calibration_equalises_rms_across_modes() {
        let voices = vec![vec![0.3f32, -0.2, 0.1, 0.05], vec![0.1, 0.2, -0.1, 0.0]];
        let ir_frames = 5;
        let seat0 = impulse_ir(ir_frames, 3, 0.4, 0.2);
        let seat1 = impulse_ir(ir_frames, 1, 0.2, 0.5);
        let centre = impulse_ir(ir_frames, 4, 0.6, 0.6);
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1];
        let out = render(&voices, &seat_irs, &centre);

        let dry = rms_of(&out.dry);
        let spatial = rms_of(&out.spatial);
        let centred = rms_of(&out.centred);
        assert!(dry > 0.0);
        assert!((dry - spatial).abs() < 1e-4, "dry {dry} spatial {spatial}");
        assert!((dry - centred).abs() < 1e-4, "dry {dry} centred {centred}");
    }

    #[test]
    fn joint_peak_above_ceiling_lands_on_the_ceiling_keeping_rms_equal() {
        let voices = vec![vec![5.0f32, -3.0, 2.0], vec![4.0, 1.0, -2.0]];
        let ir_frames = 3;
        let seat0 = impulse_ir(ir_frames, 1, 0.8, 0.3);
        let seat1 = impulse_ir(ir_frames, 0, 0.4, 0.9);
        let centre = impulse_ir(ir_frames, 1, 0.5, 0.5);
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1];
        let out = render(&voices, &seat_irs, &centre);

        let joint = peak_of(&out.dry)
            .max(peak_of(&out.spatial))
            .max(peak_of(&out.centred));
        assert!(
            joint <= PEAK_CEILING,
            "joint peak {joint} must never exceed the ceiling"
        );
        assert!(
            (joint - PEAK_CEILING).abs() < 1e-4,
            "joint peak {joint} vs ceiling {PEAK_CEILING}"
        );
        let dry = rms_of(&out.dry);
        assert!((dry - rms_of(&out.spatial)).abs() < 1e-4);
        assert!((dry - rms_of(&out.centred)).abs() < 1e-4);
    }

    #[test]
    fn shared_ceiling_scales_all_by_one_factor_to_the_ceiling() {
        let mut a = vec![1.0f64, -0.5];
        let mut b = vec![0.8, 0.4];
        let mut c = vec![0.2];
        apply_shared_ceiling(&mut [&mut a, &mut b, &mut c]);
        let scale = f64::from(PEAK_CEILING);
        assert_eq!(a, vec![1.0 * scale, -0.5 * scale]);
        assert_eq!(b, vec![0.8 * scale, 0.4 * scale]);
        assert_eq!(c, vec![0.2 * scale]);
        let peak = a
            .iter()
            .chain(&b)
            .chain(&c)
            .fold(0.0f64, |m, &s| m.max(s.abs()));
        assert!((peak - f64::from(PEAK_CEILING)).abs() < 1e-12);
    }

    #[test]
    fn shared_ceiling_leaves_below_ceiling_data_bit_untouched() {
        let mut a = vec![0.5f64, -0.25, 0.1];
        let mut b = vec![0.3, 0.2];
        let mut c = vec![-0.1];
        let (a0, b0, c0) = (a.clone(), b.clone(), c.clone());
        apply_shared_ceiling(&mut [&mut a, &mut b, &mut c]);
        assert_eq!(a, a0);
        assert_eq!(b, b0);
        assert_eq!(c, c0);
    }

    #[test]
    fn overflowing_sums_stay_finite_at_the_shared_ceiling() {
        let voices = vec![vec![f32::MAX, 0.5], vec![f32::MAX, 0.5]];
        let ir_frames = 2;
        let seat0 = impulse_ir(ir_frames, 0, 0.6, 0.4);
        let seat1 = impulse_ir(ir_frames, 1, 0.3, 0.7);
        let centre = impulse_ir(ir_frames, 0, 0.5, 0.5);
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1];
        let out = render(&voices, &seat_irs, &centre);
        for buf in [&out.dry, &out.spatial, &out.centred] {
            assert!(buf.iter().all(|s| s.is_finite()), "non-finite present");
        }
        let joint = peak_of(&out.dry)
            .max(peak_of(&out.spatial))
            .max(peak_of(&out.centred));
        assert!(
            joint <= PEAK_CEILING,
            "joint peak {joint} must never exceed the ceiling"
        );
        assert!(
            (joint - PEAK_CEILING).abs() < 1e-4,
            "joint peak {joint} vs ceiling {PEAK_CEILING}"
        );
    }

    #[test]
    fn all_silent_voices_produce_silent_finite_buffers() {
        let voices = vec![vec![0.0f32; 4], vec![0.0; 4]];
        let ir_frames = 3;
        let seat0 = impulse_ir(ir_frames, 1, 0.5, 0.3);
        let seat1 = impulse_ir(ir_frames, 0, 0.4, 0.6);
        let centre = impulse_ir(ir_frames, 2, 0.5, 0.5);
        let seat_irs: Vec<&[f32]> = vec![&seat0, &seat1];
        let out = render(&voices, &seat_irs, &centre);
        for buf in [&out.dry, &out.spatial, &out.centred] {
            assert!(buf.iter().all(|s| s.is_finite()), "non-finite present");
            assert!(buf.iter().all(|&s| s.abs() < 1e-12), "expected silence");
        }
    }

    #[test]
    fn zero_ir_keeps_silent_modes_finite_beside_a_loud_dry() {
        let voices = vec![vec![0.6f32, -0.4, 0.2], vec![0.3, 0.5, -0.1]];
        let ir_frames = 4;
        let zero_ir = vec![0.0f32; ir_frames * 2];
        let seat_irs: Vec<&[f32]> = vec![&zero_ir, &zero_ir];
        let out = render(&voices, &seat_irs, &zero_ir);

        assert!(
            out.dry.iter().any(|&s| s != 0.0),
            "dry should be non-silent"
        );
        for buf in [&out.dry, &out.spatial, &out.centred] {
            assert!(buf.iter().all(|s| s.is_finite()), "non-finite present");
        }
        assert!(out.spatial.iter().all(|&s| s == 0.0));
        assert!(out.centred.iter().all(|&s| s == 0.0));
    }
}
