//! One Temporal Brush stroke can take its alpha gain from one live Impact
//! marker. This module does not own motion, masks, brushes or A/V clocks.

use crate::impact::{ImpactPulse, IMPACT_SAMPLE_RATE};
use anyhow::{ensure, Result};
use serde::{de, Deserialize, Deserializer, Serialize};

const RATE: u128 = IMPACT_SAMPLE_RATE as u128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TemporalImpactBinding {
    pub pulse_id: u64,
    pub amount_permille: u16,
}

impl TemporalImpactBinding {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.pulse_id > 0,
            "Temporal Impact pulse ID must be positive"
        );
        ensure!(
            (1..=1_000).contains(&self.amount_permille),
            "Temporal Impact amount must be 1–1000 permille"
        );
        Ok(())
    }
}

impl<'de> Deserialize<'de> for TemporalImpactBinding {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            pulse_id: u64,
            amount_permille: u16,
        }

        let wire = Wire::deserialize(deserializer)?;
        let binding = Self {
            pulse_id: wire.pulse_id,
            amount_permille: wire.amount_permille,
        };
        binding.validate().map_err(de::Error::custom)?;
        Ok(binding)
    }
}

/// A render snapshot of one *live* pulse and the authored programme canvas.
/// It contains no stored gain samples and does not resolve any other pulse.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedTemporalImpact {
    pulse: ImpactPulse,
    amount_permille: u16,
    canvas_end_sample: u64,
}

impl ResolvedTemporalImpact {
    pub fn new(
        pulse: ImpactPulse,
        binding: TemporalImpactBinding,
        canvas_end_sample: u64,
    ) -> Result<Self> {
        binding.validate()?;
        pulse.validate()?;
        ensure!(
            pulse.id == binding.pulse_id,
            "Temporal Impact binding does not match the resolved pulse ID"
        );
        Ok(Self {
            pulse,
            amount_permille: binding.amount_permille,
            canvas_end_sample,
        })
    }

    /// Evaluate the unrounded programme time `frame * 48000 / fps`.
    /// Flash, Duck and Chroma are independent channels and are not consulted.
    pub fn gain_at_program_frame(self, frame: u64, fps: u32) -> f64 {
        let Some((numerator, denominator)) = self.positive_weight(frame, fps) else {
            return 0.0;
        };
        ((numerator as f64 / denominator as f64)
            * f64::from(self.pulse.intensity)
            * (f64::from(self.amount_permille) / 1_000.0))
            .clamp(0.0, 1.0)
    }

    /// Earliest strongest positive frame in the actual visible half-open range.
    /// A rising side is monotone before the peak; the right side starts with a
    /// plateau and is monotone thereafter. Only floor/ceil of the peak, each
    /// clamped to the range, are candidates. No iteration over the clock span.
    pub fn strongest_frame(self, first: u64, end_exclusive: u64, fps: u32) -> Option<u64> {
        if !self.active(fps) || first >= end_exclusive {
            return None;
        }
        let fps_wide = u128::from(fps);
        let end = u128::from(end_exclusive)
            .min((u128::from(self.canvas_end_sample) * fps_wide).div_ceil(RATE));
        let first = u128::from(first);
        if first >= end {
            return None;
        }
        let peak = u128::from(self.pulse.peak_sample) * fps_wide;
        let earlier = (peak / RATE).clamp(first, end - 1) as u64;
        let later = peak.div_ceil(RATE).clamp(first, end - 1) as u64;
        match (
            self.positive_weight(earlier, fps),
            self.positive_weight(later, fps),
        ) {
            (None, None) => None,
            (Some(_), None) => Some(earlier),
            (None, Some(_)) => Some(later),
            (Some((a, b)), Some((c, d))) => {
                // Every positive envelope denominator is either 1 or at
                // most MAX_IMPACT_SPAN_SAMPLES * u32::MAX; cross-products
                // are therefore exact and safely within u128.
                Some(if a * d >= c * b { earlier } else { later })
            }
        }
    }

    fn active(self, fps: u32) -> bool {
        fps > 0 && self.pulse.intensity > 0.0 && self.pulse.peak_sample < self.canvas_end_sample
    }

    /// Exact positive numerator/denominator of ImpactPulse::weight_at_sample,
    /// using the same zero boundaries, inclusive hold and unclipped attack.
    /// u64 times u32 and all time-base products below fit in u128.
    fn positive_weight(self, frame: u64, fps: u32) -> Option<(u128, u128)> {
        if !self.active(fps) {
            return None;
        }
        let fps = u128::from(fps);
        let at = u128::from(frame) * RATE;
        if at >= u128::from(self.canvas_end_sample) * fps {
            return None;
        }
        let peak = u128::from(self.pulse.peak_sample) * fps;
        if at < peak {
            let attack = u128::from(self.pulse.attack_samples) * fps;
            let rise = attack.checked_sub(peak - at)?;
            return (rise > 0).then_some((rise, attack));
        }
        let hold_end = peak + u128::from(self.pulse.hold_samples) * fps;
        if at <= hold_end {
            return Some((1, 1));
        }
        let decay = u128::from(self.pulse.decay_samples) * fps;
        let fall = (hold_end + decay).checked_sub(at)?;
        (fall > 0).then_some((fall, decay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impact::MAX_IMPACT_SAMPLE;

    fn pulse() -> ImpactPulse {
        ImpactPulse {
            id: 9,
            peak_sample: 48_000,
            attack_samples: 4_800,
            hold_samples: 2_400,
            decay_samples: 9_600,
            intensity: 0.75,
            flash: 0.25,
            duck: 0.9,
        }
    }

    fn binding() -> TemporalImpactBinding {
        TemporalImpactBinding {
            pulse_id: 9,
            amount_permille: 500,
        }
    }

    #[test]
    fn strict_wire_refuses_invalid_unknown_duplicate_or_missing_fields() {
        assert_eq!(
            serde_json::to_string(&binding()).unwrap(),
            r#"{"pulse_id":9,"amount_permille":500}"#
        );
        for input in [
            r#"{"pulse_id":0,"amount_permille":500}"#,
            r#"{"pulse_id":9,"amount_permille":0}"#,
            r#"{"pulse_id":9,"amount_permille":1001}"#,
            r#"{"pulse_id":-9,"amount_permille":500}"#,
            r#"{"pulse_id":9,"amount_permille":500.0}"#,
            r#"{"pulse_id":9,"amount_permille":500,"extra":0}"#,
            r#"{"pulse_id":9,"pulse_id":10,"amount_permille":500}"#,
            r#"{"pulse_id":9,"amount_permille":500,"amount_permille":300}"#,
            r#"{"pulse_id":9}"#,
            "null",
        ] {
            assert!(
                serde_json::from_str::<TemporalImpactBinding>(input).is_err(),
                "{input}"
            );
        }
        assert_eq!(
            serde_json::from_str::<TemporalImpactBinding>(
                r#"{"amount_permille":1000,"pulse_id":18446744073709551615}"#
            )
            .unwrap(),
            TemporalImpactBinding {
                pulse_id: u64::MAX,
                amount_permille: 1_000
            }
        );
    }

    #[test]
    fn exact_envelope_and_authoring_canvas_are_independent_of_effect_depths() {
        for fps in [24, 30, 60, 120] {
            let p = pulse();
            let r = ResolvedTemporalImpact::new(p, binding(), 60_000).unwrap();
            let other = ResolvedTemporalImpact::new(
                ImpactPulse {
                    flash: 0.0,
                    duck: 1.0,
                    ..p
                },
                binding(),
                60_000,
            )
            .unwrap();
            for f in (fps - 4)..(fps + 20) {
                let t = f64::from(f) * 48_000.0 / f64::from(fps);
                let expected = if t < 60_000.0 {
                    p.weight_at_sample(t) * 0.375
                } else {
                    0.0
                };
                let got = r.gain_at_program_frame(u64::from(f), fps);
                assert!(
                    (got - expected).abs() < 1e-14,
                    "f={f} fps={fps}: {got} vs {expected}"
                );
                assert_eq!(got, other.gain_at_program_frame(u64::from(f), fps));
            }
            assert_eq!(r.strongest_frame(0, u64::MAX, fps), Some(u64::from(fps)));
            assert_eq!(r.gain_at_program_frame(u64::MAX, fps), 0.0);
        }

        let p = ImpactPulse {
            peak_sample: 1_656,
            attack_samples: 1,
            hold_samples: 0,
            ..pulse()
        };
        let r = ResolvedTemporalImpact::new(p, binding(), 60_000).unwrap();
        // Frame one at 29 FPS falls at sample 1655 + 5/29, on a one-sample
        // attack. Nearest integer sample or millisecond would miss this gain.
        assert!((r.gain_at_program_frame(1, 29) - (5.0 / 29.0 * 0.375)).abs() < 1e-14);
        assert_eq!(r.strongest_frame(0, 2, 29), Some(1));
        let origin = ResolvedTemporalImpact::new(
            ImpactPulse {
                peak_sample: 100,
                attack_samples: 400,
                ..pulse()
            },
            binding(),
            20_000,
        )
        .unwrap();
        assert_eq!(origin.gain_at_program_frame(0, 120), 0.75 * 0.375);
    }

    #[test]
    fn dormant_invalid_and_exact_canvas_tail_never_produce_a_false_frame() {
        let p = pulse();
        assert!(ResolvedTemporalImpact::new(
            p,
            TemporalImpactBinding {
                pulse_id: 8,
                ..binding()
            },
            60_000
        )
        .is_err());
        assert!(ResolvedTemporalImpact::new(
            ImpactPulse {
                intensity: f32::NAN,
                ..p
            },
            binding(),
            60_000
        )
        .is_err());
        assert!(ResolvedTemporalImpact::new(
            ImpactPulse {
                peak_sample: u64::MAX,
                ..p
            },
            binding(),
            u64::MAX
        )
        .is_err());
        for (pulse, canvas) in [
            (p, 0),
            (p, 48_000), // Even the earlier attack is dormant.
            (
                ImpactPulse {
                    intensity: 0.0,
                    ..p
                },
                60_000,
            ),
        ] {
            let r = ResolvedTemporalImpact::new(pulse, binding(), canvas).unwrap();
            assert_eq!(r.gain_at_program_frame(23, 24), 0.0);
            assert_eq!(r.strongest_frame(0, u64::MAX, 24), None);
        }
        let r = ResolvedTemporalImpact::new(p, binding(), 50_000).unwrap();
        assert_eq!(r.strongest_frame(25, 90, 24), None);
        assert_eq!(r.gain_at_program_frame(25, 24), 0.0);
        assert_eq!(r.strongest_frame(0, 0, 120), None);
        assert_eq!(r.strongest_frame(25, 24, 120), None);
        assert_eq!(r.gain_at_program_frame(1, 0), 0.0);
        assert_eq!(r.strongest_frame(0, u64::MAX, 0), None);
        let maxed = ResolvedTemporalImpact::new(
            ImpactPulse {
                peak_sample: MAX_IMPACT_SAMPLE - 2,
                hold_samples: 0,
                decay_samples: 1,
                ..p
            },
            binding(),
            u64::MAX,
        )
        .unwrap();
        assert!(maxed.strongest_frame(0, u64::MAX, u32::MAX).is_some());
        assert_eq!(
            maxed.strongest_frame(u64::MAX - 1, u64::MAX, u32::MAX),
            None
        );
    }

    #[test]
    fn strongest_uses_true_asymmetry_and_ties_stay_earlier() {
        let times = |attack, hold, decay| {
            ResolvedTemporalImpact::new(
                ImpactPulse {
                    peak_sample: 49_000,
                    attack_samples: attack,
                    hold_samples: hold,
                    decay_samples: decay,
                    ..pulse()
                },
                binding(),
                80_000,
            )
            .unwrap()
        };
        assert_eq!(times(2_000, 0, 2_000).strongest_frame(0, 120, 24), Some(24));
        assert_eq!(times(2_000, 0, 4_000).strongest_frame(0, 120, 24), Some(25));
        assert_eq!(
            times(2_000, 3_000, 4_000).strongest_frame(0, 120, 24),
            Some(25)
        );
        assert_eq!(
            times(2_000, 3_000, 4_000).strongest_frame(26, 30, 24),
            Some(26)
        );
        assert_eq!(
            times(2_000, 3_000, 4_000).strongest_frame(0, 25, 24),
            Some(24)
        );
        assert_eq!(times(1, 0, 1).strongest_frame(0, 120, 24), None);
    }

    #[test]
    fn constant_work_picker_matches_full_integer_clock_search() {
        for fps in [7, 24, 29, 30, 60, 120, 239] {
            for (attack, hold, decay) in [(0, 0, 7), (2700, 1100, 4900), (3000, 0, 3000)] {
                for peak in [45_001, 48_000, 48_697, 49_000, 50_000] {
                    let r = ResolvedTemporalImpact::new(
                        ImpactPulse {
                            peak_sample: peak,
                            attack_samples: attack,
                            hold_samples: hold,
                            decay_samples: decay,
                            ..pulse()
                        },
                        binding(),
                        50_000,
                    )
                    .unwrap();
                    let fps64 = u64::from(fps);
                    for (first, end) in [
                        (0, 2 * fps64),
                        (fps64.saturating_sub(2), fps64 + 3),
                        (fps64, fps64 + 9),
                    ] {
                        let mut expected = None;
                        let mut best = 0.0;
                        for frame in first..end {
                            let gain = r.gain_at_program_frame(frame, fps);
                            if gain > best {
                                best = gain;
                                expected = Some(frame);
                            }
                        }
                        assert_eq!(r.strongest_frame(first, end, fps), expected,
                            "fps={fps}, peak={peak}, attack={attack}, hold={hold}, decay={decay}, range={first}..{end}");
                    }
                }
            }
        }
    }
}
