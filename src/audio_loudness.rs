//! Integrated loudness of a selected, isolated 48 kHz stereo interval.
//! ITU-R BS.1770-5 (2023), Annex 1: https://www.itu.int/rec/R-REC-BS.1770-5-202311-I
//! Annex 2 true-peak measurement and decoding are separate.

use crate::audio_range::{AUDIO_SAMPLE_RATE, MAX_RANGE_SAMPLES};

const HOP_SAMPLES: usize = AUDIO_SAMPLE_RATE as usize / 10;
const HOPS_PER_BLOCK: usize = 4;
const BLOCK_SAMPLES: usize = HOPS_PER_BLOCK * HOP_SAMPLES;
const MAX_BLOCKS: usize = (MAX_RANGE_SAMPLES as usize - BLOCK_SAMPLES) / HOP_SAMPLES + 1;
const LKFS_OFFSET: f64 = -0.691;
// Nearest f64 to 10^((-70 - (-0.691))/10). Comparing power directly
// avoids log rounding turning a value strictly above the gate into -70.
const ABSOLUTE_POWER: f64 = 1.172_465_304_582_296_4e-7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum IntegratedLoudness {
    /// Fewer than the required 19,200 input samples (400 ms).
    InsufficientDuration,
    /// Complete blocks were available but did not exceed the loudness gate.
    BelowGate,
    /// Gated integrated loudness of the stereo interval, in LUFS.
    Lufs(f64),
}

struct Coefficients {
    b: [f64; 3],
    a: [f64; 2],
}

// The 48 kHz tables are already normalized with a0 = 1. No coefficient
// interpolation, filter synthesis, or feed-forward gain normalization.
const SHELF: Coefficients = Coefficients {
    b: [
        1.535_124_859_586_97,
        -2.691_696_189_406_38,
        1.198_392_810_852_85,
    ],
    a: [-1.690_659_293_182_41, 0.732_480_774_215_85],
};
const HIGH_PASS: Coefficients = Coefficients {
    b: [1.0, -2.0, 1.0],
    a: [-1.990_047_454_833_98, 0.990_072_250_366_21],
};

#[derive(Default)]
struct Biquad {
    d1: f64,
    d2: f64,
}

impl Biquad {
    #[inline]
    fn push(&mut self, input: f64, c: &Coefficients) -> f64 {
        // Transposed direct form II. The denominator feedback terms
        // are subtracted, including the negative first-order coefficient.
        let output = c.b[0] * input + self.d1;
        self.d1 = c.b[1] * input - c.a[0] * output + self.d2;
        self.d2 = c.b[2] * input - c.a[1] * output;
        output
    }
}

#[derive(Default)]
struct KWeight {
    shelf: Biquad,
    high_pass: Biquad,
}

impl KWeight {
    #[inline]
    fn push(&mut self, input: f64) -> f64 {
        self.high_pass
            .push(self.shelf.push(input, &SHELF), &HIGH_PASS)
    }
}

/// A stream of validated finite stereo PCM samples. Every full 100 ms hop
/// contributes one energy bin; four consecutive bins define one block.
/// Only the 1,197 possible complete block powers, not the PCM, are kept.
pub(crate) struct LoudnessMeter {
    channels: [KWeight; 2],
    in_hop: usize,
    hop_energy: f64,
    bins: [f64; HOPS_PER_BLOCK],
    hops: usize,
    blocks: [f64; MAX_BLOCKS],
    block_count: usize,
}

impl LoudnessMeter {
    pub(crate) fn new() -> Self {
        Self {
            channels: std::array::from_fn(|_| KWeight::default()),
            in_hop: 0,
            hop_energy: 0.0,
            bins: [0.0; HOPS_PER_BLOCK],
            hops: 0,
            blocks: [0.0; MAX_BLOCKS],
            block_count: 0,
        }
    }

    /// The range accumulator checks input finiteness and length first.
    pub(crate) fn push_stereo(&mut self, l: f32, r: f32) {
        debug_assert!(l.is_finite() && r.is_finite());
        debug_assert!(self.hops * HOP_SAMPLES + self.in_hop < MAX_RANGE_SAMPLES as usize);
        let y_l = self.channels[0].push(f64::from(l));
        let y_r = self.channels[1].push(f64::from(r));
        // Annex 1 Table 3 gives both these channels weight 1. Adding
        // powers here equals summing their mean squares per block.
        self.hop_energy += y_l * y_l + y_r * y_r;
        self.in_hop += 1;
        if self.in_hop != HOP_SAMPLES {
            return;
        }

        self.bins[self.hops % HOPS_PER_BLOCK] = self.hop_energy;
        self.hops += 1;
        self.in_hop = 0;
        self.hop_energy = 0.0;
        if self.hops >= HOPS_PER_BLOCK {
            // Sum four independent bins instead of accumulating an
            // error-prone difference of long-running energy prefixes.
            self.blocks[self.block_count] = self.bins.iter().sum::<f64>() / BLOCK_SAMPLES as f64;
            self.block_count += 1;
        }
    }

    pub(crate) fn finish(self) -> IntegratedLoudness {
        // No tail samples are supplied to this meter, and in-progress
        // blocks have not been added to the array.
        gated_loudness(&self.blocks[..self.block_count])
    }
}

fn mean_strictly_above(powers: &[f64], threshold: f64) -> Option<f64> {
    let (mut sum, mut count) = (0.0, 0_u32);
    for &p in powers {
        if p > threshold {
            sum += p;
            count += 1;
        }
    }
    (count != 0).then(|| sum / f64::from(count))
}

fn gated_loudness(powers: &[f64]) -> IntegratedLoudness {
    if powers.is_empty() {
        return IntegratedLoudness::InsufficientDuration;
    }
    let Some(absolute_mean) = mean_strictly_above(powers, ABSOLUTE_POWER) else {
        return IntegratedLoudness::BelowGate;
    };
    // A -10 LU threshold change is a factor 1/10 in power. The
    // maximum ensures both absolute and relative predicates hold.
    let threshold = ABSOLUTE_POWER.max(absolute_mean / 10.0);
    match mean_strictly_above(powers, threshold) {
        Some(mean) => IntegratedLoudness::Lufs(LKFS_OFFSET + 10.0 * mean.log10()),
        None => IntegratedLoudness::BelowGate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn lufs(level: IntegratedLoudness) -> f64 {
        match level {
            IntegratedLoudness::Lufs(value) => value,
            other => panic!("expected numeric loudness, got {other:?}"),
        }
    }

    fn pcm(freq: f64, n: usize, amp: f64) -> f32 {
        (amp * (TAU * freq * n as f64 / 48_000.0).sin()) as f32
    }

    #[test]
    fn complete_blocks_only_and_silent_results_are_distinct() {
        let mute = |count| {
            let mut m = LoudnessMeter::new();
            for _ in 0..count {
                m.push_stereo(0.0, -0.0);
            }
            m.finish()
        };
        assert_eq!(mute(0), IntegratedLoudness::InsufficientDuration);
        assert_eq!(mute(19_199), IntegratedLoudness::InsufficientDuration);
        assert_eq!(mute(19_200), IntegratedLoudness::BelowGate);

        // A loudly populated but incomplete hop cannot create a block.
        for trailing in [4_799, 4_800] {
            let mut meter = LoudnessMeter::new();
            for _ in 0..19_200 {
                meter.push_stereo(0.0, 0.0);
            }
            for n in 0..trailing {
                meter.push_stereo(pcm(997.0, n, 0.9), 0.0);
            }
            assert_eq!(meter.block_count, 1 + usize::from(trailing == 4_800));
            if trailing < 4_800 {
                assert_eq!(meter.finish(), IntegratedLoudness::BelowGate);
            } else {
                assert!(lufs(meter.finish()).is_finite());
            }
        }

        let mut quiet = LoudnessMeter::new();
        for n in 0..38_400 {
            quiet.push_stereo(pcm(997.0, n, 1e-5), pcm(997.0, n, 2e-5));
        }
        assert_eq!(quiet.finish(), IntegratedLoudness::BelowGate);
    }

    #[test]
    fn equality_with_either_gate_is_excluded_and_absolute_gate_goes_first() {
        let next = f64::from_bits(ABSOLUTE_POWER.to_bits() + 1);
        assert_eq!(
            gated_loudness(&[ABSOLUTE_POWER]),
            IntegratedLoudness::BelowGate
        );
        assert!(lufs(gated_loudness(&[next])).is_finite());

        // Powers of 1 and 19 average to 10. One is exactly at the
        // relative threshold (10/10) and must not enter the final mean.
        let louder_only = -0.691 + 10.0 * 19.0_f64.log10();
        assert_eq!(lufs(gated_loudness(&[1.0, 19.0])), louder_only);
        let just_over = f64::from_bits(1.0_f64.to_bits() + 1);
        assert_eq!(lufs(gated_loudness(&[just_over, 19.0])), 9.309);

        // If below-absolute blocks mistakenly counted in the first
        // mean, more than two of them would incorrectly admit 1.0.
        let mut quieter = [ABSOLUTE_POWER; 102];
        quieter[7] = 1.0;
        quieter[44] = 19.0;
        assert_eq!(lufs(gated_loudness(&quieter)), louder_only);
    }

    #[test]
    fn calibration_and_stereo_channel_energy_do_not_fold_to_mono() {
        let mut left = LoudnessMeter::new();
        let mut right = LoudnessMeter::new();
        let mut dual = LoudnessMeter::new();
        let mut opposite = LoudnessMeter::new();
        for n in 0..3 * 48_000 {
            let s = pcm(997.0, n, 1.0);
            left.push_stereo(s, 0.0);
            right.push_stereo(0.0, s);
            dual.push_stereo(s, s);
            opposite.push_stereo(s, -s);
        }
        let one = lufs(left.finish());
        assert!((one - (-3.0103)).abs() < 0.01, "measured {one} LUFS");
        assert_eq!(lufs(right.finish()), one);
        let two = lufs(dual.finish());
        assert!((two - one - 3.010_299_956_639_812).abs() < 1e-12);
        assert_eq!(lufs(opposite.finish()), two);
    }

    #[test]
    fn passband_matches_the_analytical_response_of_the_two_stages() {
        // Independent complex frequency-domain calculation.
        let magnitude_squared = |freq: f64, b: [f64; 3], a: [f64; 3]| {
            let omega = TAU * freq / 48_000.0;
            let response = |co: [f64; 3]| {
                let (s1, c1) = omega.sin_cos();
                let (s2, c2) = (2.0 * omega).sin_cos();
                (co[0] + co[1] * c1 + co[2] * c2).powi(2) + (co[1] * s1 + co[2] * s2).powi(2)
            };
            response(b) / response(a)
        };
        for freq in [25.0, 1_000.0, 4_000.0] {
            let shelf = magnitude_squared(
                freq,
                [1.53512485958697, -2.69169618940638, 1.19839281085285],
                [1.0, -1.69065929318241, 0.73248077421585],
            );
            let high_pass = magnitude_squared(
                freq,
                [1.0, -2.0, 1.0],
                [1.0, -1.99004745483398, 0.99007225036621],
            );
            let expected = -0.691 + 10.0 * (0.2_f64.powi(2) * 0.5 * shelf * high_pass).log10();
            let mut actual = LoudnessMeter::new();
            for n in 0..4 * 48_000 {
                actual.push_stereo(0.0, pcm(freq, n, 0.2));
            }
            let measured = lufs(actual.finish());
            assert!(
                (measured - expected).abs() < 0.01,
                "{freq} Hz: {measured} vs {expected}"
            );
        }
    }

    #[test]
    fn piecewise_pcm_matches_a_direct_form_full_window_reference() {
        // The allocating direct form I oracle below is only a unit test.
        fn filter(input: Vec<f64>, b: [f64; 3], a: [f64; 2]) -> Vec<f64> {
            let mut y = Vec::with_capacity(input.len());
            for (i, &x) in input.iter().enumerate() {
                let noncurrent = |lag| i.checked_sub(lag);
                let x1 = noncurrent(1).map_or(0.0, |k| input[k]);
                let x2 = noncurrent(2).map_or(0.0, |k| input[k]);
                let y1 = noncurrent(1).map_or(0.0, |k| y[k]);
                let y2 = noncurrent(2).map_or(0.0, |k| y[k]);
                y.push(b[0] * x + b[1] * x1 + b[2] * x2 - a[0] * y1 - a[1] * y2);
            }
            y
        }
        let weight = |ps| {
            filter(
                filter(
                    ps,
                    [1.53512485958697, -2.69169618940638, 1.19839281085285],
                    [-1.69065929318241, 0.73248077421585],
                ),
                [1.0, -2.0, 1.0],
                [-1.99004745483398, 0.99007225036621],
            )
        };
        let mut observed = LoudnessMeter::new();
        let (mut left, mut right) = (Vec::new(), Vec::new());
        let scales = [1e-6, 0.0, 0.1, 0.002, 0.008, 0.02, 0.05];
        for n in 0..scales.len() * 24_000 + 2_397 {
            let amp = scales[(n / 24_000).min(scales.len() - 1)];
            let l = pcm(997.0, n, amp);
            let r = pcm(3121.0, n + 21, 0.57 * amp);
            observed.push_stereo(l, r);
            left.push(f64::from(l));
            right.push(f64::from(r));
        }
        let ys: Vec<_> = weight(left)
            .iter()
            .zip(weight(right))
            .map(|(l, r)| l * l + r * r)
            .collect();
        let loudness = |z: f64| -0.691 + 10.0 * z.log10();
        let qualified: Vec<_> = ys
            .windows(19_200)
            .step_by(4_800)
            .map(|w| w.iter().sum::<f64>() / w.len() as f64)
            .filter(|&z| loudness(z) > -70.0)
            .collect();
        let rgate = loudness(qualified.iter().sum::<f64>() / qualified.len() as f64) - 10.0;
        let final_blocks: Vec<_> = qualified
            .into_iter()
            .filter(|&z| loudness(z) > rgate)
            .collect();
        assert!(!final_blocks.is_empty());
        let want = loudness(final_blocks.iter().sum::<f64>() / final_blocks.len() as f64);
        let measured = lufs(observed.finish());
        assert!((measured - want).abs() < 1e-10, "{measured} vs {want}");
    }

    #[test]
    fn maximum_interval_retains_only_1197_block_energies() {
        assert_eq!(MAX_BLOCKS, 1197);
        assert!(std::mem::size_of::<LoudnessMeter>() < 10 * 1024);
        let mut meter = LoudnessMeter::new();
        for _ in 0..MAX_RANGE_SAMPLES {
            meter.push_stereo(0.0, 0.0);
        }
        assert_eq!(meter.block_count, 1197);
        assert_eq!(meter.finish(), IntegratedLoudness::BelowGate);
    }
}
