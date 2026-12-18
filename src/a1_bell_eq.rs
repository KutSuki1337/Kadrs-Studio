//! One authored 48 kHz stereo A1 bell. Processing begins with zero state
//! at the first visible source pair; frame count and tail policy belong
//! to the caller. This module does not open media or mix tracks.

use anyhow::{ensure, Result};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{f64::consts::TAU, fmt};

pub const A1_BELL_SAMPLE_RATE: u32 = 48_000;
pub const MAX_A1_BELL_SAMPLES: u64 = 5_760_000;
pub const MIN_A1_BELL_CENTER_HZ: u16 = 20;
pub const MAX_A1_BELL_CENTER_HZ: u16 = 18_000;
pub const MIN_A1_BELL_Q_MILLI: u16 = 250;
pub const MAX_A1_BELL_Q_MILLI: u16 = 8_000;
pub const MIN_A1_BELL_GAIN_CDB: i16 = -1_200;
pub const MAX_A1_BELL_GAIN_CDB: i16 = 1_200;

/// Numeric parameters stored on the selected ordinary A1 clip. One
/// sample is one stereo pair, Q is thousandths, and gain is 0.01 dB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct A1BellEq {
    pub clip_id: u64,
    pub visible_samples: u64,
    pub center_hz: u16,
    pub q_milli: u16,
    pub gain_cdb: i16,
    pub enabled: bool,
}

impl A1BellEq {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.clip_id != 0, "Bell EQ A1 требует ID звукового клипа");
        ensure!(
            (1..=MAX_A1_BELL_SAMPLES).contains(&self.visible_samples),
            "Bell EQ A1 требует от 1 до {MAX_A1_BELL_SAMPLES} стереоотсчётов"
        );
        ensure!(
            (MIN_A1_BELL_CENTER_HZ..=MAX_A1_BELL_CENTER_HZ).contains(&self.center_hz),
            "Центр Bell EQ A1 должен быть в диапазоне {MIN_A1_BELL_CENTER_HZ}–{MAX_A1_BELL_CENTER_HZ} Гц"
        );
        ensure!(
            (MIN_A1_BELL_Q_MILLI..=MAX_A1_BELL_Q_MILLI).contains(&self.q_milli),
            "Добротность Bell EQ A1 должна быть в диапазоне 0.250–8.000"
        );
        ensure!(
            (MIN_A1_BELL_GAIN_CDB..=MAX_A1_BELL_GAIN_CDB).contains(&self.gain_cdb),
            "Усиление Bell EQ A1 должно быть в диапазоне −12.00…+12.00 дБ"
        );
        Ok(())
    }

    /// Bypass and zero gain share the original render path. A malformed
    /// model does not qualify as an active filter; validate it first.
    pub fn is_active(&self) -> bool {
        self.enabled && self.gain_cdb != 0 && self.validate().is_ok()
    }
}

impl<'de> Deserialize<'de> for A1BellEq {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            clip_id: u64,
            visible_samples: u64,
            center_hz: u16,
            q_milli: u16,
            gain_cdb: i16,
            enabled: bool,
        }

        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = A1BellEq;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named A1 Bell EQ")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let wire = Wire::deserialize(de::value::MapAccessDeserializer::new(map))?;
                let eq = A1BellEq {
                    clip_id: wire.clip_id,
                    visible_samples: wire.visible_samples,
                    center_hz: wire.center_hz,
                    q_milli: wire.q_milli,
                    gain_cdb: wire.gain_cdb,
                    enabled: wire.enabled,
                };
                eq.validate().map_err(de::Error::custom)?;
                Ok(eq)
            }
        }

        // Keep only the named representation, not a positional tuple.
        d.deserialize_map(Named)
    }
}

#[derive(Clone, Copy, Debug)]
struct Coefficients {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Coefficients {
    fn peaking(eq: &A1BellEq) -> Result<Self> {
        // Peaking section from the W3C *Audio EQ Cookbook*, Working
        // Group Note (2021-06-08). Formula only; Rust implementation
        // and numeric validation are local to Kadrs:
        // https://www.w3.org/TR/audio-eq-cookbook/#peaking-eq
        let omega = TAU * f64::from(eq.center_hz) / f64::from(A1_BELL_SAMPLE_RATE);
        let (sin, cos) = omega.sin_cos();
        let q = f64::from(eq.q_milli) / 1000.0;
        let a = 10.0f64.powf(f64::from(eq.gain_cdb) / 4000.0);
        let alpha = sin / (2.0 * q);
        let alpha_a = alpha * a;
        let alpha_over_a = alpha / a;
        let a0 = 1.0 + alpha_over_a;
        ensure!(a0.is_finite() && a0 > 0.0, "Неверная нормировка Bell EQ A1");
        let common = -2.0 * cos / a0;
        let c = Self {
            b0: (1.0 + alpha_a) / a0,
            b1: common,
            b2: (1.0 - alpha_a) / a0,
            a1: common,
            a2: (1.0 - alpha_over_a) / a0,
        };
        ensure!(
            [c.b0, c.b1, c.b2, c.a1, c.a2]
                .into_iter()
                .all(f64::is_finite),
            "Нечисловые коэффициенты Bell EQ A1"
        );
        // Strict Jury conditions for z² + a1*z + a2. Both poles must
        // lie inside the unit circle, including extreme valid controls.
        ensure!(
            1.0 + c.a1 + c.a2 > 0.0 && 1.0 - c.a1 + c.a2 > 0.0 && 1.0 - c.a2 > 0.0,
            "Неустойчивые коэффициенты Bell EQ A1"
        );
        Ok(c)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Delay {
    z1: f64,
    z2: f64,
}

impl Delay {
    fn next(self, c: Coefficients, sample: f32) -> Result<(Self, f32)> {
        let x = f64::from(sample);
        let y = c.b0 * x + self.z1;
        let next = Self {
            z1: c.b1 * x - c.a1 * y + self.z2,
            z2: c.b2 * x - c.a2 * y,
        };
        let output = y as f32;
        ensure!(
            output.is_finite() && next.z1.is_finite() && next.z2.is_finite(),
            "Bell EQ A1 вышел за диапазон конечного звука"
        );
        Ok((next, output))
    }
}

/// Fixed-state f64 transposed direct form II, one independent delay
/// pair per stereo channel. A fresh instance starts at silence.
#[derive(Debug)]
pub struct BellStereo {
    coefficients: Option<Coefficients>,
    left: Delay,
    right: Delay,
}

impl BellStereo {
    pub fn new(eq: &A1BellEq) -> Result<Self> {
        eq.validate()?;
        let coefficients = if eq.enabled && eq.gain_cdb != 0 {
            Some(Coefficients::peaking(eq)?)
        } else {
            None
        };
        Ok(Self {
            coefficients,
            left: Delay::default(),
            right: Delay::default(),
        })
    }

    /// Process a single finite input pair. No gain clamp, limiter,
    /// padding, resampling or output-tail insertion. Errors commit
    /// neither channel's updated state.
    pub fn process_pair(&mut self, pair: [f32; 2]) -> Result<[f32; 2]> {
        ensure!(
            pair[0].is_finite() && pair[1].is_finite(),
            "Bell EQ A1 требует конечные входные стереоотсчёты"
        );
        let Some(c) = self.coefficients else {
            return Ok(pair);
        };
        let (left, l) = self.left.next(c, pair[0])?;
        let (right, r) = self.right.next(c, pair[1])?;
        self.left = left;
        self.right = right;
        Ok([l, r])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn eq(center_hz: u16, q_milli: u16, gain_cdb: i16) -> A1BellEq {
        A1BellEq {
            clip_id: 17,
            visible_samples: MAX_A1_BELL_SAMPLES,
            center_hz,
            q_milli,
            gain_cdb,
            enabled: true,
        }
    }

    #[test]
    fn strict_named_wire_accepts_only_exact_parameters_including_real_boolean() -> Result<()> {
        let good = r#"{"clip_id":17,"visible_samples":5760000,"center_hz":20,"q_milli":8000,"gain_cdb":-1200,"enabled":true}"#;
        let e: A1BellEq = serde_json::from_str(good)?;
        assert_eq!(e, eq(20, 8000, -1200));
        assert_eq!(serde_json::to_string(&e)?, good);
        assert!(e.is_active());
        let high = r#"{"enabled":false,"gain_cdb":1200,"q_milli":250,"center_hz":18000,"visible_samples":1,"clip_id":18446744073709551615}"#;
        let high: A1BellEq = serde_json::from_str(high)?;
        assert!(!high.is_active());
        assert_eq!(high.visible_samples, 1);
        for invalid in [
            good.replace("\"clip_id\":17", "\"clip_id\":0"),
            good.replace("5760000", "0"),
            good.replace("5760000", "5760001"),
            good.replace("5760000", "5760000.0"),
            good.replace("\"center_hz\":20", "\"center_hz\":19"),
            good.replace("\"center_hz\":20", "\"center_hz\":18001"),
            good.replace("\"center_hz\":20", "\"center_hz\":\"20\""),
            good.replace("8000", "249"),
            good.replace("8000", "8001"),
            good.replace("-1200", "-1201"),
            good.replace("-1200", "1201"),
            good.replace("-1200", "-1200.0"),
            good.replace("true", "1"),
            good.replace("true", "\"true\""),
            good.replace("true", "null"),
            good.replace(",\"enabled\":true", ""),
            good.replace("\"enabled\":true", "\"enabled\":true,\"enabled\":false"),
            good.replace("\"enabled\":true", "\"enabled\":true,\"gain_cdb\":-1200"),
            good.replace("\"enabled\":true", "\"enabled\":true,\"source\":\"x.wav\""),
            "[17,5760000,20,8000,-1200,true]".into(),
            "null".into(),
        ] {
            assert!(
                serde_json::from_str::<A1BellEq>(&invalid).is_err(),
                "{invalid}"
            );
        }
        let malformed = A1BellEq { center_hz: 0, ..e };
        assert!(!malformed.is_active());
        assert!(BellStereo::new(&malformed).is_err());
        Ok(())
    }

    // Analog prototype magnitude with explicitly prewarped test
    // frequency; no direct use of the production biquad coefficients.
    fn oracle_db(e: A1BellEq, hz: f64) -> f64 {
        let a = 10.0f64.powf(e.gain_cdb as f64 / 4000.0);
        let q = e.q_milli as f64 / 1000.0;
        let prewarp = |f: f64| (PI * f / 48_000.0).tan();
        let u = prewarp(hz) / prewarp(f64::from(e.center_hz));
        let real = 1.0 - u * u;
        20.0 * (real.hypot(u * a / q) / real.hypot(u / (a * q))).log10()
    }

    fn witness_db(e: A1BellEq, hz: f64) -> Result<f64> {
        let mut filter = BellStereo::new(&e)?;
        let phase = 2.0 * PI * hz / 48_000.0;
        let warm = if e.center_hz < 100 { 240_000 } else { 24_000 };
        let observation = 48_000;
        let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0., 0., 0., 0., 0.);
        for n in 0..warm + observation {
            let (s, c) = (phase * f64::from(n)).sin_cos();
            let y = f64::from(filter.process_pair([(0.36 * s) as f32, 0.0])?[0]);
            if n >= warm {
                ss += s * s;
                cc += c * c;
                sc += s * c;
                ys += y * s;
                yc += y * c;
            }
        }
        // Least-squares sine+cosine amplitude, so the test need not
        // align any observation length to an integer number of cycles.
        let det = ss * cc - sc * sc;
        let sine = (cc * ys - sc * yc) / det;
        let cosine = (ss * yc - sc * ys) / det;
        Ok(20.0 * (sine.hypot(cosine) / 0.36).log10())
    }

    #[test]
    fn measured_center_off_band_and_half_gain_width_match_independent_prototype() -> Result<()> {
        let mut worst: f64 = 0.0;
        let mut checked = 0;
        for center in [20, 1_777, 18_000] {
            for q_milli in [250, 8_000] {
                for gain in [-1_200, 1_200] {
                    let e = eq(center, q_milli, gain);
                    let inv_q = 1000.0 / q_milli as f64;
                    let u = (inv_q + (4.0 + inv_q * inv_q).sqrt()) / 2.0;
                    let center_warped = (PI * f64::from(center) / 48_000.0).tan();
                    let edge = |ratio: f64| 48_000.0 / PI * (ratio * center_warped).atan();
                    for (hz, specific) in [
                        (f64::from(center), Some(gain as f64 / 100.0)),
                        (edge(1.0 / u), Some(gain as f64 / 200.0)),
                        (edge(u), Some(gain as f64 / 200.0)),
                        (edge(0.1), None),
                        (edge(10.0), None),
                    ] {
                        let predicted = oracle_db(e, hz);
                        if let Some(specific) = specific {
                            assert!((predicted - specific).abs() < 1e-9);
                        }
                        let measured = witness_db(e, hz)?;
                        let diff = (predicted - measured).abs();
                        worst = worst.max(diff);
                        checked += 1;
                        assert!(
                            diff < 0.0002,
                            "{e:?}, {hz} Hz: {measured} vs {predicted} dB"
                        );
                    }
                }
            }
        }
        println!("{checked} measured filter-frequency cases; maximum absolute error {worst:.9} dB");
        Ok(())
    }

    #[test]
    fn independent_direct_form_one_confirms_initial_state_stereo_and_no_clipping() -> Result<()> {
        let e = eq(18_000, 250, 1_200);
        // Independent bilinear expansion of the analog quadratic with
        // K=tan(w0/2) and separate [x[n-1],x[n-2],y[n-1],y[n-2]].
        let k = (PI * 18_000.0 / 48_000.0).tan();
        let k2 = k * k;
        let a = 10.0f64.powf(0.3);
        let gain = k * a / 0.25;
        let loss = k / (0.25 * a);
        let b = [1.0 + gain + k2, 2.0 * (k2 - 1.0), 1.0 - gain + k2];
        let d = [1.0 + loss + k2, 2.0 * (k2 - 1.0), 1.0 - loss + k2];
        let mut mono = [[0.0; 4]; 2];
        let mut bell = BellStereo::new(&e)?;
        let mut absolute_peak = 0.0f32;
        let mut first = [0.0; 2];
        for n in 0..8192 {
            let p = [
                if n == 0 {
                    0.8
                } else {
                    (0.23 * f64::from(n)).sin() as f32 * 0.32
                },
                if n < 31 {
                    0.0
                } else {
                    (0.13 * f64::from(n)).sin() as f32 * -0.13
                },
            ];
            let got = bell.process_pair(p)?;
            for i in 0..2 {
                let [x1, x2, y1, y2] = mono[i];
                let x = f64::from(p[i]);
                let y = (b[0] * x + b[1] * x1 + b[2] * x2 - d[1] * y1 - d[2] * y2) / d[0];
                mono[i] = [x, x1, y, y1];
                assert!((f64::from(got[i]) - y).abs() <= 2e-7, "{n}/{i}");
                absolute_peak = absolute_peak.max(got[i].abs());
            }
            if n < 31 {
                assert_eq!(got[1], 0.);
            }
            if n == 0 {
                first = got;
            }
        }
        assert!(absolute_peak > 1.0); // no hidden limiter
        assert_eq!(
            BellStereo::new(&e)?
                .process_pair([0.8, 0.0])?
                .map(f32::to_bits),
            first.map(f32::to_bits),
        );
        Ok(())
    }

    #[test]
    fn wet_errors_do_not_advance_either_lane_and_dry_is_bit_exact() -> Result<()> {
        let active = eq(18_000, 250, 1_200);
        let bypassed = A1BellEq {
            enabled: false,
            ..active
        };
        let zero = A1BellEq {
            gain_cdb: 0,
            ..active
        };
        for e in [bypassed, zero] {
            assert!(!e.is_active());
            let mut filter = BellStereo::new(&e)?;
            for p in [
                [-0.0, f32::from_bits(1)],
                [f32::MAX, -f32::MAX],
                [0.13, -3.0],
            ] {
                assert_eq!(
                    filter.process_pair(p)?.map(f32::to_bits),
                    p.map(f32::to_bits)
                );
            }
            assert!(filter.process_pair([f32::NEG_INFINITY, 0.0]).is_err());
        }
        let mut actual = BellStereo::new(&active)?;
        let mut expected = BellStereo::new(&active)?;
        for p in [[0.2, -0.31], [0.0, 0.7]] {
            assert_eq!(actual.process_pair(p)?, expected.process_pair(p)?);
        }
        for bad in [[0.33, f32::NAN], [f32::INFINITY, 0.25], [0.8, f32::MAX]] {
            assert!(actual.process_pair(bad).is_err());
        }
        for p in [[0.2, 0.05], [0.0, -0.3], [0.0, 0.0]] {
            assert_eq!(
                actual.process_pair(p)?.map(f32::to_bits),
                expected.process_pair(p)?.map(f32::to_bits)
            );
        }
        Ok(())
    }

    #[test]
    fn extremes_settle_to_unity_at_dc_and_nyquist_and_decay_from_zero_input() -> Result<()> {
        for center in [20, 18_000] {
            for q in [250, 8_000] {
                for gain in [-1_200, 1_200] {
                    let mut filter = BellStereo::new(&eq(center, q, gain))?;
                    let mut observed = [0.0; 2];
                    for n in 0..200_000 {
                        observed =
                            filter.process_pair([0.3, if n % 2 == 0 { -0.23 } else { 0.23 }])?;
                    }
                    assert!((observed[0] - 0.3).abs() <= 1e-6);
                    assert!((observed[1] - 0.23).abs() <= 1e-6);
                    for _ in 0..200_000 {
                        observed = filter.process_pair([0.0; 2])?;
                    }
                    assert!(observed.into_iter().all(|x| x.abs() < 1e-6));
                }
            }
        }
        Ok(())
    }
}
