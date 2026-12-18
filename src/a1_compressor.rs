//! One A1 stereo-linked peak compressor. The renderer owns file identity,
//! trim, and output count; this kernel processes exactly one supplied pair
//! at a time, starting with zero reduction at the visible source IN.

use anyhow::{ensure, Result};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

pub const A1_COMPRESSOR_SAMPLE_RATE: u32 = 48_000;
pub const MAX_A1_COMPRESSOR_SAMPLES: u64 = 5_760_000;
pub const MIN_A1_COMPRESSOR_THRESHOLD_CDB: i16 = -6_000;
pub const MAX_A1_COMPRESSOR_THRESHOLD_CDB: i16 = 0;
pub const MIN_A1_COMPRESSOR_RATIO_MILLI: u16 = 1_000;
pub const MAX_A1_COMPRESSOR_RATIO_MILLI: u16 = 20_000;
pub const MIN_A1_COMPRESSOR_ATTACK_MS: u16 = 1;
pub const MAX_A1_COMPRESSOR_ATTACK_MS: u16 = 250;
pub const MIN_A1_COMPRESSOR_RELEASE_MS: u16 = 10;
pub const MAX_A1_COMPRESSOR_RELEASE_MS: u16 = 2_000;

/// Exact authored controls, independent of any live detector state.
/// `visible_samples` counts stereo sample pairs on the 48 kHz clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct A1Compressor {
    pub clip_id: u64,
    pub visible_samples: u64,
    pub threshold_cdb: i16,
    pub ratio_milli: u16,
    pub attack_ms: u16,
    pub release_ms: u16,
    pub enabled: bool,
}

impl A1Compressor {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.clip_id > 0, "Компрессор A1 требует ID звукового клипа");
        ensure!(
            (1..=MAX_A1_COMPRESSOR_SAMPLES).contains(&self.visible_samples),
            "Компрессор A1 требует от 1 до {MAX_A1_COMPRESSOR_SAMPLES} стереоотсчётов"
        );
        ensure!(
            (MIN_A1_COMPRESSOR_THRESHOLD_CDB..=MAX_A1_COMPRESSOR_THRESHOLD_CDB)
                .contains(&self.threshold_cdb),
            "Порог компрессора A1 должен быть в диапазоне −60.00…0.00 дБFS"
        );
        ensure!(
            (MIN_A1_COMPRESSOR_RATIO_MILLI..=MAX_A1_COMPRESSOR_RATIO_MILLI)
                .contains(&self.ratio_milli),
            "Степень сжатия A1 должна быть в диапазоне 1.000:1…20.000:1"
        );
        ensure!(
            (MIN_A1_COMPRESSOR_ATTACK_MS..=MAX_A1_COMPRESSOR_ATTACK_MS).contains(&self.attack_ms),
            "Атака компрессора A1 должна быть в диапазоне {MIN_A1_COMPRESSOR_ATTACK_MS}–{MAX_A1_COMPRESSOR_ATTACK_MS} мс"
        );
        ensure!(
            (MIN_A1_COMPRESSOR_RELEASE_MS..=MAX_A1_COMPRESSOR_RELEASE_MS)
                .contains(&self.release_ms),
            "Восстановление компрессора A1 должно быть в диапазоне {MIN_A1_COMPRESSOR_RELEASE_MS}–{MAX_A1_COMPRESSOR_RELEASE_MS} мс"
        );
        Ok(())
    }

    /// Only a valid enabled model with a non-identity ratio is active.
    /// The owner must still validate a dormant model before saving it.
    pub fn is_active(&self) -> bool {
        self.enabled && self.ratio_milli != MIN_A1_COMPRESSOR_RATIO_MILLI && self.validate().is_ok()
    }
}

impl<'de> Deserialize<'de> for A1Compressor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            clip_id: u64,
            visible_samples: u64,
            threshold_cdb: i16,
            ratio_milli: u16,
            attack_ms: u16,
            release_ms: u16,
            enabled: bool,
        }

        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = A1Compressor;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named A1 compressor")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let wire = Wire::deserialize(de::value::MapAccessDeserializer::new(map))?;
                let compressor = A1Compressor {
                    clip_id: wire.clip_id,
                    visible_samples: wire.visible_samples,
                    threshold_cdb: wire.threshold_cdb,
                    ratio_milli: wire.ratio_milli,
                    attack_ms: wire.attack_ms,
                    release_ms: wire.release_ms,
                    enabled: wire.enabled,
                };
                compressor.validate().map_err(de::Error::custom)?;
                Ok(compressor)
            }
        }

        d.deserialize_map(Named)
    }
}

#[derive(Debug)]
struct Ballistics {
    threshold_dbfs: f64,
    slope: f64,
    attack: f64,
    release: f64,
}

/// Feed-forward, hard-knee sample-peak compressor with one f64 reduction
/// state shared by the left and right channels. No makeup gain, limiter,
/// lookahead, resampling, or release tail is generated here.
#[derive(Debug)]
pub struct CompressorStereo {
    coefficients: Option<Ballistics>,
    reduction_db: f64,
}

impl CompressorStereo {
    pub fn new(settings: &A1Compressor) -> Result<Self> {
        settings.validate()?;
        let coefficients =
            if settings.enabled && settings.ratio_milli != MIN_A1_COMPRESSOR_RATIO_MILLI {
                let rate_per_ms = f64::from(A1_COMPRESSOR_SAMPLE_RATE) / 1_000.0;
                // 1 - exp(-1/tau), calculated stably even for long release.
                let increment = |ms: u16| -(-1.0 / (rate_per_ms * f64::from(ms))).exp_m1();
                let ratio = f64::from(settings.ratio_milli) / 1_000.0;
                Some(Ballistics {
                    threshold_dbfs: f64::from(settings.threshold_cdb) / 100.0,
                    slope: 1.0 - 1.0 / ratio,
                    attack: increment(settings.attack_ms),
                    release: increment(settings.release_ms),
                })
            } else {
                None
            };
        Ok(Self {
            coefficients,
            reduction_db: 0.0,
        })
    }

    /// Process one finite stereo pair. A failed call does not advance
    /// either channel or the combined detector. Exact bypass returns the
    /// original f32 values, including signed zero and subnormals.
    pub fn process_pair(&mut self, pair: [f32; 2]) -> Result<[f32; 2]> {
        ensure!(
            pair[0].is_finite() && pair[1].is_finite(),
            "Компрессор A1 требует конечные входные стереоотсчёты"
        );
        let Some(c) = &self.coefficients else {
            return Ok(pair);
        };

        let peak = f64::from(pair[0].abs().max(pair[1].abs()));
        let target = if peak == 0.0 {
            0.0
        } else {
            (20.0 * peak.log10() - c.threshold_dbfs).max(0.0) * c.slope
        };
        let previous = self.reduction_db;
        let amount = if target > previous {
            c.attack
        } else {
            c.release
        };
        let reduction_db = previous + amount * (target - previous);
        let output = if reduction_db == 0.0 {
            pair
        } else {
            let gain = 10.0f64.powf(-reduction_db / 20.0);
            pair.map(|sample| (f64::from(sample) * gain) as f32)
        };
        ensure!(
            reduction_db.is_finite() && output[0].is_finite() && output[1].is_finite(),
            "Компрессор A1 вышел за диапазон конечного звука"
        );
        self.reduction_db = reduction_db;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> A1Compressor {
        A1Compressor {
            clip_id: 67,
            visible_samples: 5_760_000,
            threshold_cdb: -1_800,
            ratio_milli: 4_000,
            attack_ms: 10,
            release_ms: 100,
            enabled: true,
        }
    }

    #[test]
    fn strict_named_limits_boolean_and_identity_policy() -> Result<()> {
        let good = r#"{"clip_id":67,"visible_samples":5760000,"threshold_cdb":-1800,"ratio_milli":4000,"attack_ms":10,"release_ms":100,"enabled":true}"#;
        let s: A1Compressor = serde_json::from_str(good)?;
        assert_eq!(s, settings());
        assert_eq!(serde_json::to_string(&s)?, good);
        assert!(s.is_active());
        let extremes = [
            A1Compressor {
                clip_id: u64::MAX,
                visible_samples: 1,
                threshold_cdb: -6000,
                ratio_milli: 1000,
                attack_ms: 1,
                release_ms: 10,
                enabled: true,
            },
            A1Compressor {
                threshold_cdb: 0,
                ratio_milli: 20000,
                attack_ms: 250,
                release_ms: 2000,
                enabled: false,
                ..s
            },
        ];
        for bound in extremes {
            bound.validate()?;
            assert!(!bound.is_active());
            assert_eq!(
                serde_json::from_str::<A1Compressor>(&serde_json::to_string(&bound)?)?,
                bound
            );
        }
        for bad in [
            good.replace("\"clip_id\":67", "\"clip_id\":0"),
            good.replace("5760000", "5760001"),
            good.replace("5760000", "0"),
            good.replace("-1800", "-6001"),
            good.replace("-1800", "1"),
            good.replace("-1800", "-1800.0"),
            good.replace("4000", "999"),
            good.replace("4000", "20001"),
            good.replace("\"attack_ms\":10", "\"attack_ms\":0"),
            good.replace("\"attack_ms\":10", "\"attack_ms\":251"),
            good.replace("\"release_ms\":100", "\"release_ms\":9"),
            good.replace("\"release_ms\":100", "\"release_ms\":2001"),
            good.replace("true", "null"),
            good.replace("true", "1"),
            good.replace("true", "\"false\""),
            good.replace(",\"enabled\":true", ""),
            good.replace("\"enabled\":true", "\"enabled\":true,\"enabled\":false"),
            good.replace("\"enabled\":true", "\"enabled\":true,\"ratio_milli\":4000"),
            good.replace("\"enabled\":true", "\"enabled\":true,\"mode\":\"limit\""),
            "[67,5760000,-1800,4000,10,100,true]".into(),
            "null".into(),
        ] {
            assert!(serde_json::from_str::<A1Compressor>(&bad).is_err(), "{bad}");
        }
        let malformed = A1Compressor { attack_ms: 0, ..s };
        assert!(!malformed.is_active());
        assert!(CompressorStereo::new(&malformed).is_err());
        Ok(())
    }

    fn check_one(actual: [f32; 2], input: [f32; 2], expected_db: f64) {
        // Use e-based amplitude conversion, independent of the actual
        // power-of-ten path. Compare freshly rounded float32 outputs.
        let gain = (-expected_db * std::f64::consts::LN_10 / 20.0).exp();
        for (out, dry) in actual.into_iter().zip(input) {
            assert!(out.is_finite());
            let expected = (f64::from(dry) * gain) as f32;
            assert!(
                (out - expected).abs() <= 2.0 * f32::EPSILON * dry.abs(),
                "{out} vs {expected}, r={expected_db}"
            );
            assert_eq!(out.is_sign_negative(), dry.is_sign_negative());
        }
    }

    #[test]
    fn closed_form_step_mid_target_quiet_silence_and_release_at_both_stereo_peaks() -> Result<()> {
        let mut dsp = CompressorStereo::new(&settings())?;
        let (mut start, mut checked) = (0.0f64, 0);
        let above = |peak: f64| 15.0 * (peak * 10.0f64.powf(0.9)).log10().max(0.0);
        for (peak, on_right, count, tau) in [
            (0.625f32, false, 1_440, 480), // Attack at +level, at least one full 1/e time.
            (0.25, true, 9_600, 4_800),    // Target remains nonzero but lower: release.
            (0.0, false, 4_800, 4_800),    // Silence relaxes state without a produced tail.
            (0.04, true, 4_800, 4_800),    // Quiet above silence, still below threshold.
            (0.875, true, 2_400, 480),     // Return to attack and change dominant channel.
        ] {
            let target = if peak == 0.0 {
                0.0
            } else {
                above(f64::from(peak))
            };
            assert_eq!(start < target, tau == 480);
            for n in 1..=count {
                let main = if n % 2 == 0 { peak } else { -peak };
                let other = if n % 3 == 0 {
                    peak * 0.18
                } else {
                    peak * -0.13
                };
                let input = if on_right {
                    [other, main]
                } else {
                    [main, other]
                };
                let expected_db =
                    target + (start - target) * (-(f64::from(n)) / f64::from(tau)).exp();
                let wet = dsp.process_pair(input)?;
                check_one(wet, input, expected_db);
                if n == tau && peak != 0.0 {
                    let dominant = usize::from(on_right);
                    let measured =
                        -20.0 * (f64::from(wet[dominant]) / f64::from(input[dominant])).log10();
                    let expected_one_e =
                        start / std::f64::consts::E + target * (1.0 - 1.0 / std::f64::consts::E);
                    assert!((measured - expected_one_e).abs() < 0.000002);
                }
                checked += 1;
            }
            start = target + (start - target) * (-f64::from(count) / f64::from(tau)).exp();
        }
        println!("{checked} physical stereo pairs matched independent piecewise closed form, including nonzero release target");
        Ok(())
    }

    #[test]
    fn extreme_tau_ratio_and_threshold_controls_have_expected_attack_and_release() -> Result<()> {
        for (attack_ms, release_ms, ratio_milli, threshold_cdb) in [
            (1u16, 10u16, 20_000u16, -6_000i16),
            (250, 2_000, 20_000, 0),
            (250, 2_000, 1_001, -6_000),
        ] {
            let mut dsp = CompressorStereo::new(&A1Compressor {
                attack_ms,
                release_ms,
                ratio_milli,
                threshold_cdb,
                ..settings()
            })?;
            let high = [1.25f32, -0.37];
            let low = [-0.0003f32, 0.0007];
            let static_ratio = f64::from(ratio_milli) / 1000.0;
            let excess_db = 20.0 * f64::from(high[0]).ln() / std::f64::consts::LN_10
                - f64::from(threshold_cdb) / 100.0;
            let wanted = excess_db - excess_db / static_ratio;
            let rise = i32::from(attack_ms) * 48;
            let fall = i32::from(release_ms) * 48;
            for n in 1..=rise {
                let expected = wanted * (1.0 - (-f64::from(n) / f64::from(rise)).exp());
                let wet = dsp.process_pair(high)?;
                if n == 1 {
                    assert!(wet[0] > 1.0, "not a limiter");
                }
                check_one(wet, high, expected);
            }
            let plateau = wanted * (1.0 - 1.0 / std::f64::consts::E);
            for n in 1..=fall {
                check_one(
                    dsp.process_pair(low)?,
                    low,
                    plateau * (-f64::from(n) / f64::from(fall)).exp(),
                );
            }
        }
        Ok(())
    }

    #[test]
    fn dry_bits_exact_no_lookahead_or_state_advancement_on_bad_input() -> Result<()> {
        for dormant in [
            A1Compressor {
                ratio_milli: 1000,
                ..settings()
            },
            A1Compressor {
                enabled: false,
                ..settings()
            },
        ] {
            let mut dry = CompressorStereo::new(&dormant)?;
            for pair in [
                [-0.0, f32::from_bits(1)],
                [f32::MAX, -f32::MAX],
                [0.75, -3.0],
            ] {
                assert_eq!(
                    dry.process_pair(pair)?.map(f32::to_bits),
                    pair.map(f32::to_bits)
                );
            }
            assert!(dry.process_pair([f32::NAN, 0.0]).is_err());
        }
        let mut live = CompressorStereo::new(&settings())?;
        let mut reference = CompressorStereo::new(&settings())?;
        let below = [0.0625, -0.03125];
        assert_eq!(live.process_pair(below)?, below);
        assert_eq!(reference.process_pair(below)?, below);
        for pair in [[0.8, -0.45], [0.0, 0.66]] {
            assert_eq!(live.process_pair(pair)?, reference.process_pair(pair)?);
        }
        for pair in [
            [0.8, f32::NEG_INFINITY],
            [f32::NAN, 0.67],
            [f32::INFINITY, 0.66],
        ] {
            assert!(live.process_pair(pair).is_err());
        }
        for pair in [
            [-0.81, 0.18],
            [-0.0, 0.0],
            [0.002, -0.03],
            [f32::MAX, -f32::MAX],
        ] {
            assert_eq!(
                live.process_pair(pair)?.map(f32::to_bits),
                reference.process_pair(pair)?.map(f32::to_bits)
            );
        }
        let mut fresh = CompressorStereo::new(&settings())?;
        assert_eq!(fresh.process_pair(below)?, below);
        assert!(std::mem::size_of::<CompressorStereo>() <= 64);
        println!(
            "fixed Rust state: {} bytes on this host (no heap)",
            std::mem::size_of::<CompressorStereo>()
        );
        Ok(())
    }
}
