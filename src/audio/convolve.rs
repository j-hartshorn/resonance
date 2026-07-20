use sofar::filter::Filter;
use sofar::render::Renderer;

use crate::tuning::CONVOLVE_PARTITION_LEN;

#[allow(dead_code)]
pub(crate) struct Convolver {
    renderer: Renderer,
}

#[allow(dead_code)]
impl Convolver {
    pub(crate) fn new(ir: &[f32]) -> Convolver {
        let (left, right) = deinterleave(ir);
        let filter_len = left.len();
        let filter = Filter {
            left,
            right,
            ldelay: 0.0,
            rdelay: 0.0,
        };
        let mut renderer = Renderer::builder(filter_len)
            .with_partition_len(CONVOLVE_PARTITION_LEN)
            .build()
            .expect("renderer builds for an embedded BRIR");
        renderer
            .set_filter(&filter)
            .expect("filter length matches the builder");
        Convolver { renderer }
    }

    pub(crate) fn process(&mut self, input: &[f32], left: &mut [f32], right: &mut [f32]) {
        assert_eq!(
            input.len() % CONVOLVE_PARTITION_LEN,
            0,
            "convolver input must be a whole number of partitions"
        );
        self.renderer
            .process_block(input, left, right)
            .expect("partition-multiple block of matching output length");
    }

    pub(crate) fn reset(&mut self) {
        self.renderer.reset();
    }
}

#[allow(dead_code)]
fn deinterleave(ir: &[f32]) -> (Box<[f32]>, Box<[f32]>) {
    let frames = ir.len() / 2;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for frame in ir.chunks_exact(2) {
        left.push(frame[0]);
        right.push(frame[1]);
    }
    (left.into_boxed_slice(), right.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::brir::Brirs;

    struct Lcg(u64);

    impl Lcg {
        fn signal(seed: u64, len: usize) -> Vec<f32> {
            let mut state = Lcg(seed);
            (0..len).map(|_| state.next()).collect()
        }

        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let unit = (self.0 >> 40) as f32 / (1u64 << 24) as f32;
            unit * 2.0 - 1.0
        }
    }

    // Independent time-domain oracle: causal prefix of the zero-state convolution,
    // indexing the interleaved IR directly (no production deinterleave/convolve).
    fn naive_convolve(input: &[f32], ir: &[f32]) -> (Vec<f32>, Vec<f32>) {
        let frames = ir.len() / 2;
        let mut left = vec![0.0f32; input.len()];
        let mut right = vec![0.0f32; input.len()];
        for i in 0..input.len() {
            let mut acc_l = 0.0f64;
            let mut acc_r = 0.0f64;
            for k in 0..=i.min(frames - 1) {
                let x = f64::from(input[i - k]);
                acc_l += f64::from(ir[2 * k]) * x;
                acc_r += f64::from(ir[2 * k + 1]) * x;
            }
            left[i] = acc_l as f32;
            right[i] = acc_r as f32;
        }
        (left, right)
    }

    fn process_chunked(ir: &[f32], input: &[f32], chunks: &[usize]) -> (Vec<f32>, Vec<f32>) {
        assert_eq!(chunks.iter().sum::<usize>(), input.len());
        let mut conv = Convolver::new(ir);
        let mut left = Vec::with_capacity(input.len());
        let mut right = Vec::with_capacity(input.len());
        let mut off = 0;
        for &len in chunks {
            let mut l = vec![0.0f32; len];
            let mut r = vec![0.0f32; len];
            conv.process(&input[off..off + len], &mut l, &mut r);
            left.extend_from_slice(&l);
            right.extend_from_slice(&r);
            off += len;
        }
        (left, right)
    }

    fn synthetic_ir(frames: usize) -> Vec<f32> {
        let mut ir = vec![0.0f32; frames * 2];
        for k in 0..frames {
            let decay = (-(k as f32) / 40.0).exp();
            ir[2 * k] = decay * (0.3 + 0.1 * (k as f32 * 0.7).sin());
            ir[2 * k + 1] = decay * (0.2 - 0.15 * (k as f32 * 0.5).cos());
        }
        ir
    }

    fn assert_matches_oracle(ir: &[f32], input: &[f32], chunkings: &[&[usize]], tol: f32) {
        let (oracle_l, oracle_r) = naive_convolve(input, ir);
        for chunks in chunkings {
            let (left, right) = process_chunked(ir, input, chunks);
            for i in 0..input.len() {
                assert!(
                    (left[i] - oracle_l[i]).abs() < tol,
                    "left[{i}] chunks {chunks:?}: {} vs {}",
                    left[i],
                    oracle_l[i]
                );
                assert!(
                    (right[i] - oracle_r[i]).abs() < tol,
                    "right[{i}] chunks {chunks:?}: {} vs {}",
                    right[i],
                    oracle_r[i]
                );
            }
        }
    }

    #[test]
    fn matches_oracle_for_a_synthetic_ir_across_chunkings() {
        let ir = synthetic_ir(200);
        let input = Lcg::signal(0x1234_5678, 256);
        let chunkings: &[&[usize]] = &[
            &[256],
            &[64, 64, 64, 64],
            &[128, 128],
            &[192, 64],
            &[64, 128, 64],
        ];
        assert_matches_oracle(&ir, &input, chunkings, 1e-4);
    }

    #[test]
    fn matches_oracle_for_a_real_brir_across_chunkings() {
        let brirs = Brirs::prepare(48_000).unwrap();
        let ir = brirs.centre().ir();
        let input = Lcg::signal(0x0BAD_F00D, 384);
        let chunkings: &[&[usize]] = &[&[384], &[64, 64, 64, 64, 64, 64], &[128, 256], &[192, 192]];
        assert_matches_oracle(ir, &input, chunkings, 1e-4);
    }

    #[test]
    fn partition_length_is_the_costed_sixty_four_frames() {
        assert_eq!(CONVOLVE_PARTITION_LEN, 64);
    }

    #[test]
    #[should_panic(expected = "partition")]
    fn non_partition_multiple_input_is_rejected() {
        let ir = synthetic_ir(200);
        let mut conv = Convolver::new(&ir);
        let input = vec![0.0f32; 63];
        let mut left = vec![0.0f32; 63];
        let mut right = vec![0.0f32; 63];
        conv.process(&input, &mut left, &mut right);
    }

    #[test]
    fn reset_forgets_history() {
        let brirs = Brirs::prepare(48_000).unwrap();
        let ir = brirs.centre().ir();

        let mut conv = Convolver::new(ir);
        let priming = Lcg::signal(0xFEED_BEEF, 128);
        let mut scratch_l = vec![0.0f32; 128];
        let mut scratch_r = vec![0.0f32; 128];
        conv.process(&priming, &mut scratch_l, &mut scratch_r);
        conv.reset();

        let fresh_signal = Lcg::signal(0x00C0_FFEE, 192);
        let mut after_l = vec![0.0f32; 192];
        let mut after_r = vec![0.0f32; 192];
        conv.process(&fresh_signal, &mut after_l, &mut after_r);

        let mut clean = Convolver::new(ir);
        let mut clean_l = vec![0.0f32; 192];
        let mut clean_r = vec![0.0f32; 192];
        clean.process(&fresh_signal, &mut clean_l, &mut clean_r);

        assert_eq!(after_l, clean_l);
        assert_eq!(after_r, clean_r);
    }

    #[test]
    fn unit_energy_ir_preserves_broadband_energy() {
        let brirs = Brirs::prepare(48_000).unwrap();
        let ir = brirs.centre().ir();
        let input = Lcg::signal(0xDEAD_BEEF, 16_384);

        let mut conv = Convolver::new(ir);
        let mut left = vec![0.0f32; input.len()];
        let mut right = vec![0.0f32; input.len()];
        conv.process(&input, &mut left, &mut right);

        let input_energy: f64 = input.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let output_energy: f64 = left
            .iter()
            .chain(&right)
            .map(|&s| f64::from(s) * f64::from(s))
            .sum();
        let ratio = output_energy / input_energy;
        assert!((0.8..=1.2).contains(&ratio), "energy ratio {ratio}");
    }
}
