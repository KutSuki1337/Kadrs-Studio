//! Fixed two-stage DSP for one matching A1 binding. Source reads, trim,
//! invocation count, existing clip gain and Program mix belong to the
//! caller. This is not a configurable bus or an arbitrary effect list.

use crate::{
    a1_bell_eq::{A1BellEq, BellStereo},
    a1_compressor::{A1Compressor, CompressorStereo},
};
use anyhow::{ensure, Result};

/// One old Bell followed by one old compressor. Each begins with zero
/// state at visible source IN. The established f32 Bell output is the
/// input to the compressor, including its linked stereo peak detector.
#[derive(Debug)]
pub struct BellThenCompressorStereo {
    bell: BellStereo,
    compressor: CompressorStereo,
}

impl BellThenCompressorStereo {
    pub fn new(bell: &A1BellEq, compressor: &A1Compressor) -> Result<Self> {
        ensure!(
            bell.clip_id == compressor.clip_id,
            "Bell EQ и компрессор должны относиться к одному клипу A1"
        );
        ensure!(
            bell.visible_samples == compressor.visible_samples,
            "Bell EQ и компрессор должны иметь одинаковый диапазон отсчётов A1"
        );
        Ok(Self {
            bell: BellStereo::new(bell)?,
            compressor: CompressorStereo::new(compressor)?,
        })
    }

    /// One source pair, one output pair, no appended tail. The Bell
    /// rejects nonfinite input/output before either stage can advance;
    /// the compressor only attenuates a finite upstream pair.
    pub fn process_pair(&mut self, pair: [f32; 2]) -> Result<[f32; 2]> {
        let after_bell = self.bell.process_pair(pair)?;
        self.compressor.process_pair(after_bell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::{LN_10, PI};

    fn settings() -> (A1BellEq, A1Compressor) {
        (
            A1BellEq {
                clip_id: 7,
                visible_samples: 24_000,
                center_hz: 2_400,
                q_milli: 930,
                gain_cdb: 1_150,
                enabled: true,
            },
            A1Compressor {
                clip_id: 7,
                visible_samples: 24_000,
                threshold_cdb: -1_900,
                ratio_milli: 6_500,
                attack_ms: 4,
                release_ms: 74,
                enabled: true,
            },
        )
    }

    #[test]
    fn both_validated_bindings_must_describe_the_same_selected_clip_and_extent() {
        let (bell, comp) = settings();
        assert!(BellThenCompressorStereo::new(&bell, &comp).is_ok());
        for bad in [
            A1Compressor { clip_id: 8, ..comp },
            A1Compressor {
                visible_samples: 23_999,
                ..comp
            },
            A1Compressor {
                visible_samples: 23_999,
                enabled: false,
                ..comp
            },
            A1Compressor {
                release_ms: 0,
                ..comp
            },
        ] {
            assert!(BellThenCompressorStereo::new(&bell, &bad).is_err());
        }
        for bad in [
            A1BellEq {
                gain_cdb: 1201,
                enabled: false,
                ..bell
            },
            A1BellEq { q_milli: 0, ..bell },
        ] {
            assert!(BellThenCompressorStereo::new(&bad, &comp).is_err());
        }
        let invalid_bell = A1BellEq { clip_id: 0, ..bell };
        let invalid_comp = A1Compressor { clip_id: 0, ..comp };
        assert!(BellThenCompressorStereo::new(&invalid_bell, &invalid_comp).is_err());
        let invalid_bell = A1BellEq {
            visible_samples: 0,
            ..bell
        };
        let invalid_comp = A1Compressor {
            visible_samples: 0,
            ..comp
        };
        assert!(BellThenCompressorStereo::new(&invalid_bell, &invalid_comp).is_err());
    }

    fn probe_pair(n: usize) -> [f32; 2] {
        let t = n as f64 / 48_000.0;
        let s = (2.0 * PI * 2_400.0 * t).sin();
        let a = (2.0 * PI * 313.0 * t).cos();
        let b = (2.0 * PI * 7_911.0 * t).sin();
        let (l, r) = match n {
            0..700 => (0.0, 0.0),
            700..2_107 => (0.014 * s, 0.021 * a),
            2_107..7_600 => (0.41 * s + 0.05 * a, -0.076 * b),
            7_600..9_900 => (-0.04 * b, 0.36 * s - 0.027 * a),
            9_900..13_311 => (0.017 * b, -0.011 * s),
            13_311..15_200 => (0.0, 0.0),
            15_200..20_007 => (0.074 * a, -0.53 * s),
            _ => (0.135, -0.127 + 0.068 * s),
        };
        // Exact f32 inputs on the PCM16 grid, identical to normalized
        // i16 samples at the input to the real streaming renderer.
        [
            (l * 32768.0).round() as f32 / 32768.0,
            (r * 32768.0).round() as f32 / 32768.0,
        ]
    }

    #[test]
    fn four_dispatch_states_equal_old_stages_and_dry_identity_is_bit_exact() -> Result<()> {
        for (be, ce) in [(true, true), (true, false), (false, true), (false, false)] {
            let (mut bell, mut comp) = settings();
            bell.enabled = be;
            comp.enabled = ce;
            let mut chain = BellThenCompressorStereo::new(&bell, &comp)?;
            let mut equal_bell = BellStereo::new(&bell)?;
            let mut equal_comp = CompressorStereo::new(&comp)?;
            for n in 0..24_000 {
                let pair = probe_pair(n);
                let output = chain.process_pair(pair)?.map(f32::to_bits);
                let expected = match (be, ce) {
                    (true, true) => equal_comp.process_pair(equal_bell.process_pair(pair)?)?,
                    (true, false) => equal_bell.process_pair(pair)?,
                    (false, true) => equal_comp.process_pair(pair)?,
                    (false, false) => pair,
                };
                assert_eq!(output, expected.map(f32::to_bits), "stage {be}/{ce} at {n}");
            }
        }

        let (mut bell, mut comp) = settings();
        bell.gain_cdb = 0;
        comp.ratio_milli = 1_000;
        let mut chain = BellThenCompressorStereo::new(&bell, &comp)?;
        for pair in [
            [-0.0, f32::from_bits(1)],
            [f32::MAX, -f32::MAX],
            [-0.8125, 0.99],
        ] {
            assert_eq!(
                chain.process_pair(pair)?.map(f32::to_bits),
                pair.map(f32::to_bits)
            );
        }
        Ok(())
    }

    #[test]
    fn failed_bell_input_does_not_change_either_stage_state() -> Result<()> {
        let (mut bell, comp) = settings();
        bell.center_hz = 18_000;
        bell.q_milli = 250;
        bell.gain_cdb = 1_200;
        let mut chain = BellThenCompressorStereo::new(&bell, &comp)?;
        let mut reference = BellThenCompressorStereo::new(&bell, &comp)?;
        for n in 3_000..3_024 {
            assert_eq!(
                chain.process_pair(probe_pair(n))?,
                reference.process_pair(probe_pair(n))?
            );
        }
        for bad in [[f32::NAN, 0.3], [0.7, f32::NEG_INFINITY], [0.37, f32::MAX]] {
            assert!(chain.process_pair(bad).is_err());
        }
        for n in 3_024..3_100 {
            let pair = probe_pair(n);
            assert_eq!(
                chain.process_pair(pair)?.map(f32::to_bits),
                reference.process_pair(pair)?.map(f32::to_bits)
            );
        }
        Ok(())
    }

    // Independent Bell oracle: start from the prewarped analog prototype,
    // expand the bilinear transform, then run direct-form I, not DF-II-T.
    struct ReferenceBell {
        numerator: [f64; 3],
        denominator: [f64; 3],
        channels: [[f64; 4]; 2],
    }

    impl ReferenceBell {
        fn new(e: &A1BellEq) -> Self {
            let k = (PI * f64::from(e.center_hz) / 48_000.0).tan();
            let swing = (f64::from(e.gain_cdb) * LN_10 / 4000.0).exp();
            let width = k * 1000.0 / f64::from(e.q_milli);
            let expand = |d: f64| [1.0 + d + k * k, 2.0 * (k * k - 1.0), 1.0 - d + k * k];
            Self {
                numerator: expand(width * swing),
                denominator: expand(width / swing),
                channels: [[0.0; 4]; 2],
            }
        }

        fn pair(&mut self, p: [f32; 2]) -> [f64; 2] {
            std::array::from_fn(|i| {
                let [x1, x2, y1, y2] = self.channels[i];
                let [b0, b1, b2] = self.numerator;
                let [a0, a1, a2] = self.denominator;
                let x = f64::from(p[i]);
                let y = (b0 * x + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2) / a0;
                self.channels[i] = [x, x1, y, y1];
                y
            })
        }
    }

    // Independent dynamics oracle: amplitude threshold and natural log,
    // with the retained weight of the old state rather than its increment.
    struct ReferenceDynamics {
        threshold_amplitude: f64,
        inverse_ratio: f64,
        retain_attack: f64,
        retain_release: f64,
        state: f64,
    }

    impl ReferenceDynamics {
        fn new(c: &A1Compressor) -> Self {
            let retain = |ms| (-1.0 / (48.0 * f64::from(ms))).exp();
            Self {
                threshold_amplitude: (f64::from(c.threshold_cdb) * LN_10 / 2_000.0).exp(),
                inverse_ratio: 1_000.0 / f64::from(c.ratio_milli),
                retain_attack: retain(c.attack_ms),
                retain_release: retain(c.release_ms),
                state: 0.0,
            }
        }

        fn pair(&mut self, p: [f64; 2]) -> [f32; 2] {
            let peak = p[0].abs().max(p[1].abs());
            let target = if peak <= self.threshold_amplitude {
                0.0
            } else {
                let over = 20.0 * (peak / self.threshold_amplitude).ln() / LN_10;
                over - over * self.inverse_ratio
            };
            let retained = if target > self.state {
                self.retain_attack
            } else {
                self.retain_release
            };
            self.state = target * (1.0 - retained) + self.state * retained;
            let gain = (-self.state * LN_10 / 20.0).exp();
            p.map(|x| (x * gain) as f32)
        }
    }

    #[test]
    fn independent_order_oracle_detects_reversal_and_omitting_the_interstage_float32() -> Result<()>
    {
        let (bell, comp) = settings();
        let mut dut = BellThenCompressorStereo::new(&bell, &comp)?;
        let mut ref_b = ReferenceBell::new(&bell);
        let mut ref_c = ReferenceDynamics::new(&comp);
        let mut wrong_unrounded = ReferenceDynamics::new(&comp);
        let mut wrong_order_c = ReferenceDynamics::new(&comp);
        let mut wrong_order_b = ReferenceBell::new(&bell);
        let mut exact = 0;
        let mut distinguish_rounding = 0;
        let mut distinguish_order = 0;
        let mut worst: f64 = 0.0;
        let mut order_peak: f64 = 0.0;
        for n in 0..24_000 {
            let source = probe_pair(n);
            let b64 = ref_b.pair(source);
            let correct = ref_c.pair(b64.map(|x| f64::from(x as f32)));
            let fusion = wrong_unrounded.pair(b64);
            let reversed = wrong_order_b
                .pair(wrong_order_c.pair(source.map(f64::from)))
                .map(|x| x as f32);
            let got = dut.process_pair(source)?;
            for i in 0..2 {
                let matched = got[i].to_bits() == correct[i].to_bits();
                if matched {
                    exact += 1;
                    if got[i].to_bits() != fusion[i].to_bits() {
                        distinguish_rounding += 1;
                    }
                }
                let diff = (f64::from(got[i]) - f64::from(correct[i])).abs();
                worst = worst.max(diff);
                assert!(diff < 2.0e-7, "pair {n}/{i}: {got:?} vs {correct:?}");
                let order_diff = (f64::from(got[i]) - f64::from(reversed[i])).abs();
                order_peak = order_peak.max(order_diff);
                if order_diff > 0.001 {
                    distinguish_order += 1;
                }
            }
        }
        assert!(exact > 47_990, "precision baseline: {exact}");
        assert!(
            distinguish_rounding > 1_000,
            "interstage sample cast: {distinguish_rounding}"
        );
        assert!(
            distinguish_order > 5_000 && order_peak > 0.1,
            "reversed chain: {distinguish_order}/{order_peak}"
        );
        println!("48000 scalar results: independent exact bits={exact}, max |Δ|={worst:.9}; no-interstage cast differs for {distinguish_rounding}; wrong order differs >.001 for {distinguish_order}, max |Δ|={order_peak:.6}");
        Ok(())
    }
}
